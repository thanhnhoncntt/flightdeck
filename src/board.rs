//! Flightdeck Board v0.4 domain model, workspace detection, presets, policy guardrails, and store.

#[path = "autopilot.rs"]
pub mod autopilot;
#[path = "gh_sync.rs"]
pub mod gh_sync;
#[path = "remote_board.rs"]
pub mod remote_board;
#[path = "state_sync.rs"]
pub mod state_sync;

pub use crate::machine::normalize_git_remote_key;

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::board_ops::{self, Overlap};
use crate::machine::{self, MachineConfig, WorkspaceEntry};
use crate::paths;

/// Canonical column role used across all workspaces and mapped to external 3-state trackers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColumnKind {
    Queue,
    Active,
    Gate,
    Done,
}

impl ColumnKind {
    /// Maps the 4 canonical Flightdeck column kinds onto 3-state external issue trackers.
    pub fn external_state(self) -> &'static str {
        match self {
            Self::Queue => "Todo",
            Self::Active | Self::Gate => "In Progress",
            Self::Done => "Done",
        }
    }
}

/// Workspace git isolation strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IsolationMode {
    WorktreePr,
    SharedTrunk,
}

/// Git hosting forge for a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeKind {
    Github,
    Gitlab,
    Local,
}

/// External or local issue tracker backing a workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrackerKind {
    Local,
    GithubIssues,
    GitlabIssues,
    Jira,
}

/// Merge strategy applied when landing a repo track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeStrategy {
    Squash,
    Merge,
    Trunk,
}

/// Workspace orchestration mode: manual observer, event-driven AI coordinator, or zero-lead autopilot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OrchestrationMode {
    #[default]
    Observer,
    Coordinator,
    Autopilot,
}

impl OrchestrationMode {
    /// Returns the canonical kebab-case mode name (`"observer"`, `"coordinator"`, or `"autopilot"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observer => "observer",
            Self::Coordinator => "coordinator",
            Self::Autopilot => "autopilot",
        }
    }

    /// Parses `"observer"`, `"coordinator"`, or `"autopilot"` (case-insensitive).
    pub fn parse(raw: &str) -> Result<Self, String> {
        raw.parse()
    }
}

impl FromStr for OrchestrationMode {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "observer" => Ok(Self::Observer),
            "coordinator" => Ok(Self::Coordinator),
            "autopilot" => Ok(Self::Autopilot),
            other => Err(format!(
                "invalid orchestration_mode {other:?} (expected \"observer\", \"coordinator\", or \"autopilot\")"
            )),
        }
    }
}

/// Resolves the effective orchestration mode for `manifest`, preserving v0.4/v0.5 `autopilot` compatibility.
pub fn effective_orchestration_mode(manifest: &ProjectManifest) -> OrchestrationMode {
    if let Some(mode) = manifest.orchestration_mode {
        mode
    } else if manifest.autopilot {
        OrchestrationMode::Autopilot
    } else {
        OrchestrationMode::Observer
    }
}

/// Resolves the effective coordinator tool family, defaulting to `"claude"`.
pub fn effective_coordinator_tool(manifest: &ProjectManifest) -> &str {
    manifest
        .coordinator_tool
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("claude")
}

/// Validates a Herdr terminal address such as `"t112"` or `"nhons-macbook-pro/t112"`.
pub fn validate_terminal_addr(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c == '\0') {
        return Err(format!("invalid terminal address {raw:?}"));
    }
    let valid_seg = |seg: &str| {
        !seg.is_empty()
            && !seg.starts_with('-')
            && seg != "."
            && seg != ".."
            && !seg.contains("..")
            && seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && seg.chars().any(|c| c.is_ascii_alphanumeric())
    };
    if let Some((machine_part, term_part)) = trimmed.split_once('/') {
        if term_part.contains('/') {
            return Err(format!(
                "invalid terminal address {raw:?} (expected \"<term>\" or \"<machine>/<term>\")"
            ));
        }
        machine::validate_machine_name(machine_part)?;
        if !valid_seg(term_part) {
            return Err(format!(
                "invalid terminal address {raw:?} (allowed segment chars: A-Z, a-z, 0-9, ., _, -)"
            ));
        }
        Ok(format!("{machine_part}/{term_part}"))
    } else {
        if !valid_seg(trimmed) {
            return Err(format!(
                "invalid terminal address {raw:?} (allowed chars: A-Z, a-z, 0-9, ., _, -; no leading -)"
            ));
        }
        Ok(trimmed.to_string())
    }
}

/// Bounded side-effect hook executed only on explicit human approval of a gate column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GateHook {
    #[default]
    None,
    CommitTrunk,
    GhMergeSquash,
    GhMerge,
    GhCloseIssue,
}

/// Outcome of a bounded `GateHook` executed during human gate approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateHookResult {
    pub hook: GateHook,
    pub ok: bool,
    pub summary: String,
    pub detail: String,
}

fn null_as_default<'de, D, T>(de: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(de)?.unwrap_or_default())
}

fn deserialize_string_or_vec<'de, D>(de: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    match Option::<OneOrMany>::deserialize(de)? {
        None => Ok(Vec::new()),
        Some(OneOrMany::One(s)) => Ok(s
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()),
        Some(OneOrMany::Many(v)) => Ok(v),
    }
}

fn default_target() -> String {
    "main".into()
}

fn default_forge() -> ForgeKind {
    ForgeKind::Github
}

fn default_merge() -> MergeStrategy {
    MergeStrategy::Squash
}

fn default_group() -> String {
    "Personal".into()
}

fn default_isolation() -> IsolationMode {
    IsolationMode::WorktreePr
}

fn default_tracker() -> TrackerKind {
    TrackerKind::Local
}

fn default_track_status() -> String {
    "active".into()
}

fn default_epoch() -> u32 {
    1
}

fn default_max_attempts() -> u32 {
    3
}

fn default_autopilot_tool() -> String {
    "agy".into()
}

fn default_review_tool() -> String {
    "claude".into()
}

fn default_timeout_mins() -> u32 {
    25
}

fn deserialize_opt_opt_string<'de, D>(de: D) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(de)?))
}

fn deserialize_opt_opt_u32<'de, D>(de: D) -> Result<Option<Option<u32>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Some(Option::<u32>::deserialize(de)?))
}

/// Caller identity used to enforce human-only gate boundaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Actor {
    #[default]
    Human,
    Agent,
}

impl Actor {
    /// Parses `"human"` or `"agent"` (case-insensitive).
    pub fn parse(raw: &str) -> Result<Self, String> {
        raw.parse()
    }

    /// Parses an optional actor string, defaulting to `Actor::Human` when omitted.
    pub fn from_opt(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => s.parse(),
            None => Ok(Self::Human),
        }
    }
}

impl FromStr for Actor {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "human" => Ok(Self::Human),
            "agent" => Ok(Self::Agent),
            other => Err(format!(
                "invalid actor {other:?} (expected \"human\" or \"agent\")"
            )),
        }
    }
}

/// One repository discovered during read-only workspace inspection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedRepo {
    pub name: String,
    pub path: String,
    pub forge: ForgeKind,
    pub default_branch: String,
}

/// Read-only auto-detection report for a candidate local project directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectionReport {
    pub dir: String,
    pub exists: bool,
    pub has_board: bool,
    pub repo_count: usize,
    pub repos: Vec<DetectedRepo>,
    pub forge: ForgeKind,
    pub default_branch: String,
    pub has_ios: bool,
    pub has_worktrees: bool,
    pub suggested_preset: String,
    pub suggested_group: String,
    pub summary: String,
}

/// Bounded set of project manifest fields safe for AI or UI patching (never mutates `id` or `profile`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPatch {
    pub name: Option<String>,
    pub group: Option<String>,
    pub mode_label: Option<String>,
    pub isolation: Option<IsolationMode>,
    pub tracker: Option<TrackerKind>,
    pub scopes: Option<Vec<String>>,
    pub repos: Option<Vec<RepoSpec>>,
    pub max_attempts: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_opt_opt_string")]
    pub state_repo: Option<Option<String>>,
    pub sync_enabled: Option<bool>,
    pub autopilot: Option<bool>,
    pub orchestration_mode: Option<OrchestrationMode>,
    #[serde(default, deserialize_with = "deserialize_opt_opt_string")]
    pub coordinator_terminal: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_opt_string")]
    pub coordinator_tool: Option<Option<String>>,
    pub autopilot_tool: Option<String>,
    pub autopilot_review_tool: Option<String>,
    pub autopilot_timeout_mins: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_opt_opt_string")]
    pub autopilot_machine: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_opt_u32")]
    pub autopilot_workers: Option<Option<u32>>,
    pub allow_parallel_scopes: Option<bool>,
    pub autopilot_skip_permissions: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_opt_string")]
    pub gh_repo: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_opt_string")]
    pub gh_label: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_opt_string")]
    pub id_prefix: Option<Option<String>>,
}

/// One card specification inside `BoardStore::create_cards_batch`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchCardInput {
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub col: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub scopes: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub needs: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub brief: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub decisions: Vec<DecisionGate>,
    #[serde(default)]
    pub priority: u8,
    #[serde(default)]
    pub external_ref: Option<String>,
}

/// Worker execution verdict, verification proof, and optional 3-line PO summary.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerReport {
    pub verdict: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub head_sha: Option<String>,
    #[serde(default)]
    pub evidence: Option<Vec<EvidenceBadge>>,
    #[serde(default)]
    pub summary_changed: Option<String>,
    #[serde(default)]
    pub summary_verified: Option<String>,
    #[serde(default)]
    pub summary_risk: Option<String>,
}

/// Execution plan returned by `prepare_run_agent` for spawning a Herdr agent tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPlan {
    pub folder: String,
    pub tab_name: String,
    pub argv: Vec<String>,
    pub prompt: String,
    pub machine: String,
    pub branch: Option<String>,
    pub worktree: Option<String>,
    #[serde(default)]
    pub skip_permissions: bool,
}

/// One machine checkout participating in a unified multi-machine workspace view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutInfo {
    pub machine: String,
    pub root: String,
    pub local: bool,
    pub ws_id: String,
    pub online: bool,
}

/// Cached hybrid state-repo sync status reported per workspace in `view_json()`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStateInfo {
    pub repo: Option<String>,
    pub last_sync_ms: Option<u64>,
    pub status: String,
    pub error: Option<String>,
}

/// Repository definition inside `.flightdeck/project.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSpec {
    pub name: String,
    pub path: String,
    #[serde(default = "default_target")]
    pub target: String,
    #[serde(default = "default_forge")]
    pub forge: ForgeKind,
    #[serde(default = "default_merge")]
    pub merge: MergeStrategy,
    #[serde(default, deserialize_with = "null_as_default")]
    pub after: Vec<String>,
}

/// Customizable Kanban column stored in `.flightdeck/board.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnDef {
    pub id: String,
    pub name: String,
    pub kind: ColumnKind,
    #[serde(default, deserialize_with = "null_as_default")]
    pub playbook: String,
    #[serde(default)]
    pub heavy_lock: bool,
    #[serde(default)]
    pub diff_last_writer: bool,
    #[serde(default)]
    pub requires_capability: Option<String>,
    #[serde(default)]
    pub ddl_lock: bool,
    #[serde(default)]
    pub approve_label: Option<String>,
    #[serde(default)]
    pub approve_to: Option<String>,
    #[serde(default)]
    pub bounce_to: Option<String>,
    #[serde(default)]
    pub gate_hook: GateHook,
}

/// Workspace metadata stored in `.flightdeck/project.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectManifest {
    pub id: String,
    pub name: String,
    #[serde(default = "default_group")]
    pub group: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_key: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default = "default_isolation")]
    pub isolation: IsolationMode,
    #[serde(default = "default_tracker")]
    pub tracker: TrackerKind,
    #[serde(default, deserialize_with = "null_as_default")]
    pub mode_label: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub scopes: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub repos: Vec<RepoSpec>,
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    #[serde(default)]
    pub state_repo: Option<String>,
    #[serde(default)]
    pub sync_enabled: bool,
    #[serde(default)]
    pub autopilot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestration_mode: Option<OrchestrationMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_terminal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_tool: Option<String>,
    #[serde(default = "default_autopilot_tool")]
    pub autopilot_tool: String,
    #[serde(default = "default_review_tool")]
    pub autopilot_review_tool: String,
    #[serde(default = "default_timeout_mins")]
    pub autopilot_timeout_mins: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autopilot_machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autopilot_workers: Option<u32>,
    #[serde(default)]
    pub allow_parallel_scopes: bool,
    #[serde(default)]
    pub autopilot_skip_permissions: bool,
    #[serde(default)]
    pub gh_repo: Option<String>,
    #[serde(default)]
    pub gh_label: Option<String>,
    #[serde(default)]
    pub id_prefix: Option<String>,
}

/// Per-workspace column layout stored in `.flightdeck/board.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardConfig {
    pub columns: Vec<ColumnDef>,
}

/// Card-hoisted repository execution track (worktree/branch/PR/terminal survives bounces).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecTrack {
    pub label: String,
    #[serde(default = "default_track_status")]
    pub status: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub repo: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub branch: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub worktree: String,
    #[serde(default)]
    pub merge: Option<MergeStrategy>,
    #[serde(default)]
    pub pr: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub after: Vec<String>,
    #[serde(default)]
    pub terminal: Option<String>,
}

/// Verification proof badge pinned to `head_sha`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceBadge {
    pub text: String,
    pub ok: bool,
}

/// Captured visual proof attached to a card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotRef {
    pub label: String,
    pub path: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub caption: String,
}

/// One selectable option inside a product/architecture decision gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionOption {
    pub title: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub desc: String,
}

/// Human decision gate embedded on a card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionGate {
    pub id: String,
    pub title: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub options: Vec<DecisionOption>,
    #[serde(default)]
    pub picked: Option<usize>,
}

/// Worker question queued for the Coordinator (and optionally escalated to the human PO).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAsk {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_terminal: Option<String>,
    pub question: String,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default)]
    pub escalated_to_po: bool,
}

/// Host-local coordinator wakeup event persisted in `.flightdeck/coord-inbox.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordEvent {
    pub id: String,
    pub kind: String,
    pub card_id: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_terminal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_id: Option<String>,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at_ms: Option<u64>,
}

/// Step-spine audit entry recorded on a card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardStep {
    pub name: String,
    pub status: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub summary: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub dur: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub log: String,
}

/// Durable task card stored atomically at `.flightdeck/tasks/<id>.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub id: String,
    pub title: String,
    pub col: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub scopes: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub needs: Vec<String>,
    #[serde(default)]
    pub owner_machine: Option<String>,
    #[serde(default = "default_epoch")]
    pub attempt_epoch: u32,
    #[serde(default)]
    pub last_writer_model: Option<String>,
    #[serde(default)]
    pub head_sha: Option<String>,
    #[serde(default)]
    pub stale_evidence: bool,
    #[serde(default)]
    pub hold_reason: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub tracks: Vec<ExecTrack>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub evidence: Vec<EvidenceBadge>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub screenshots: Vec<ScreenshotRef>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub decisions: Vec<DecisionGate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asks: Vec<PendingAsk>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub brief: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub steps: Vec<CardStep>,
    #[serde(default)]
    pub external_ref: Option<String>,
    #[serde(default)]
    pub summary_changed: Option<String>,
    #[serde(default)]
    pub summary_verified: Option<String>,
    #[serde(default)]
    pub summary_risk: Option<String>,
    #[serde(default)]
    pub started_at_ms: Option<u64>,
    #[serde(default)]
    pub last_activity_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<u64>,
    #[serde(default)]
    pub priority: u8,
}

impl Default for Card {
    fn default() -> Self {
        Self {
            id: String::new(),
            title: String::new(),
            col: String::new(),
            scopes: Vec::new(),
            needs: Vec::new(),
            owner_machine: None,
            attempt_epoch: 1,
            last_writer_model: None,
            head_sha: None,
            stale_evidence: false,
            hold_reason: None,
            tracks: Vec::new(),
            evidence: Vec::new(),
            screenshots: Vec::new(),
            decisions: Vec::new(),
            asks: Vec::new(),
            brief: Vec::new(),
            steps: Vec::new(),
            external_ref: None,
            summary_changed: None,
            summary_verified: None,
            summary_risk: None,
            started_at_ms: None,
            last_activity_ms: None,
            created_at_ms: None,
            updated_at_ms: None,
            priority: 0,
        }
    }
}

/// Returns the machine-readable v0.4 board schema, enum values, validation bounds, and actor policy.
pub fn board_schema_json() -> Value {
    json!({
        "version": "0.4",
        "enums": {
            "column_kinds": ["queue", "active", "gate", "done"],
            "gate_hooks": ["none", "commit-trunk", "gh-merge-squash", "gh-merge", "gh-close-issue"],
            "isolations": ["worktree-pr", "shared-trunk"],
            "forges": ["github", "gitlab", "local"],
            "trackers": ["local", "github-issues", "gitlab-issues", "jira"],
            "merge_strategies": ["squash", "merge", "trunk"],
            "agent_tools": ["agy", "claude", "codex"],
            "orchestration_modes": ["observer", "coordinator", "autopilot"],
            "presets": [
                "simple",
                "multi-repo-pr",
                "multi-repo-mr",
                "monorepo-ui",
                "shared-trunk"
            ],
            "preset_aliases": {
                "default": "simple",
                "bfg-strict": "multi-repo-pr",
                "greennation-gitlab": "multi-repo-mr",
                "postluma-monolith": "monorepo-ui",
                "shopms-trunk": "shared-trunk"
            },
            "actors": ["human", "agent"]
        },
        "bounds": {
            "min_columns": 2,
            "max_columns": 12,
            "require_queue": true,
            "require_done": true,
            "max_attempts_min": 1,
            "max_attempts_max": 10,
            "autopilot_timeout_mins_min": 5,
            "autopilot_timeout_mins_max": 240,
            "batch_min": 1,
            "batch_max": 25,
            "id_prefix_pattern": "^[A-Za-z][A-Za-z0-9]{0,7}$",
            "gh_repo_pattern": "^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$"
        },
        "ai_allowed_actions": [
            "board.schema",
            "board.context",
            "board.detect",
            "board.create_card",
            "board.create_batch",
            "board.save_card",
            "board.move_card",
            "board.bounce_card",
            "board.report_result",
            "board.revalidate_card",
            "board.save_columns",
            "board.patch_project",
            "board.scan_overlaps",
            "board.prepare_run",
            "board.link_terminal",
            "board.sync_gh",
            "board.autopilot_tick",
            "board.register_remote",
            "board.ask",
            "board.reply",
            "board.followup"
        ],
        "human_only_actions": [
            "approve on gate columns",
            "execute gate hooks on approval",
            "bypass gate directly into done",
            "resume held cards",
            "remove, rename, or retype existing gate columns",
            "modify gate_hook on any column",
            "enable autopilot",
            "change orchestration_mode, coordinator_terminal, or coordinator_tool",
            "modify gh_repo",
            "raise max_attempts",
            "modify auth profiles",
            "read or write outside target workspace"
        ],
        "policy": {
            "gate_approval": "actor=human required to approve cards on gate columns",
            "gate_hooks": "bounded enum executed only on actor=human gate approval; actor=agent cannot modify gate_hook",
            "gate_bypass": "actor=agent cannot move cards past or out of a gate column into done",
            "save_card": "cannot mutate col, hold_reason, attempt_epoch, stale_evidence, or picked decisions",
            "revalidate": "requires a valid hex commit head_sha and/or passing evidence badges",
            "resume": "actor=human required to clear hold_reason",
            "max_attempts": "actor=agent cannot raise manifest.max_attempts",
            "autopilot": "defaults to false (observer mode); actor=agent cannot enable autopilot; timeout bounded 5..=240 mins",
            "gh_repo": "actor=agent cannot modify gh_repo",
            "create_batch": "validates all 1..=25 cards before writing, rolls back on write error, and allocates monotonic sequential IDs",
            "report_result": "refuses held cards; verdict=pass advances active card one column (never skipping a gate into done); verdict=fail bounces with circuit breaker",
            "sync_gh": "requires maintainer-applied gh_label; matches only external_ref, never hijacks unrelated cards or pulls cards out of active/gate/done",
            "register_remote": "registers a validated remote workspace bridged via argv-only hc exec --on <machine>",
            "auth_profiles": "machine.json auth profiles and manifest.profile cannot be mutated via patch_project",
            "workspace_scope": "workspace_context_json exposes only the requested workspace without machine secrets"
        }
    })
}

/// Inspects `dir` purely read-only to discover git repositories, forge, default branch, iOS projects,
/// worktrees, and suggested workflow preset/group.
pub fn detect_workspace(dir: &Path) -> DetectionReport {
    let expanded = expand_path(dir);
    let dir_str = expanded.to_string_lossy().into_owned();
    let path_is_company = is_company_path(&dir_str);

    if !expanded.is_dir() {
        return DetectionReport {
            dir: dir_str,
            exists: false,
            has_board: false,
            repo_count: 0,
            repos: Vec::new(),
            forge: ForgeKind::Local,
            default_branch: "main".into(),
            has_ios: false,
            has_worktrees: false,
            suggested_preset: "simple".into(),
            suggested_group: if path_is_company {
                "Company".into()
            } else {
                "Personal".into()
            },
            summary: "Folder not found".into(),
        };
    }

    let has_board = expanded.join(".flightdeck/project.json").is_file();
    let mut repos = Vec::new();
    let mut has_worktrees = std::fs::read_dir(expanded.join(".flightdeck/worktrees"))
        .ok()
        .is_some_and(|mut it| it.any(|e| e.is_ok()));
    let mut remote_is_company = false;

    let root_git = board_ops::read_repo_git_info(&expanded);
    let root_is_git = root_git.is_some();
    if let Some(info) = root_git {
        has_worktrees |= info.has_worktrees;
        remote_is_company |= is_company_remote(&info);
        let root_name = expanded
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("repo")
            .to_string();
        repos.push(DetectedRepo {
            name: root_name,
            path: ".".into(),
            forge: info.forge,
            default_branch: info.default_branch,
        });
    }

    let mut children = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&expanded) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if is_skipped_scan_dir(name) {
                continue;
            }
            children.push((name.to_string(), path));
        }
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, child_path) in &children {
        if let Some(info) = board_ops::read_repo_git_info(child_path) {
            if root_is_git && info.is_submodule {
                continue;
            }
            has_worktrees |= info.has_worktrees;
            remote_is_company |= is_company_remote(&info);
            repos.push(DetectedRepo {
                name: name.clone(),
                path: name.clone(),
                forge: info.forge,
                default_branch: info.default_branch,
            });
        }
    }

    let has_ios = dir_has_ios_marker(&expanded)
        || children
            .iter()
            .any(|(name, child)| name.eq_ignore_ascii_case("ios") || dir_has_ios_marker(child));

    let repo_count = repos.len();
    let forge = aggregate_forge(&repos);
    let default_branch = aggregate_default_branch(&repos);

    let suggested_preset = if repo_count >= 2 && forge == ForgeKind::Gitlab {
        "multi-repo-mr"
    } else if repo_count >= 2 {
        "multi-repo-pr"
    } else if has_ios || default_branch == "master" {
        "shared-trunk"
    } else if repo_count == 1 {
        "monorepo-ui"
    } else {
        "simple"
    }
    .to_string();

    let suggested_group = if path_is_company || remote_is_company {
        "Company".into()
    } else {
        "Personal".into()
    };

    let summary =
        format_detection_summary(repo_count, forge, has_ios, &default_branch, has_worktrees);

    DetectionReport {
        dir: dir_str,
        exists: true,
        has_board,
        repo_count,
        repos,
        forge,
        default_branch,
        has_ios,
        has_worktrees,
        suggested_preset,
        suggested_group,
        summary,
    }
}

/// Validates and normalizes board columns under v0.3 bounds (2..=12, Queue+Done required, valid targets).
pub fn validate_columns(columns: &[ColumnDef]) -> Result<Vec<ColumnDef>, String> {
    if columns.len() < 2 {
        return Err("board must keep at least 2 columns".into());
    }
    if columns.len() > 12 {
        return Err("board cannot have more than 12 columns".into());
    }
    let mut seen = HashSet::new();
    let mut normalized = Vec::with_capacity(columns.len());
    for raw in columns {
        let mut col = raw.clone();
        col.id = col.id.trim().to_string();
        col.name = col.name.trim().to_string();
        col.playbook = col.playbook.trim().to_string();
        col.requires_capability = non_empty_opt(col.requires_capability.take());
        col.approve_label = non_empty_opt(col.approve_label.take());
        col.approve_to = non_empty_opt(col.approve_to.take());
        col.bounce_to = non_empty_opt(col.bounce_to.take());
        if col.id.is_empty() {
            return Err("column id must not be empty".into());
        }
        if !col
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return Err(format!(
                "invalid column id {:?} (allowed: A-Z, a-z, 0-9, _, -)",
                col.id
            ));
        }
        if !seen.insert(col.id.clone()) {
            return Err(format!("duplicate column id {:?}", col.id));
        }
        if col.name.is_empty() {
            return Err(format!("column {:?} name must not be empty", col.id));
        }
        if col.kind != ColumnKind::Gate && col.gate_hook != GateHook::None {
            return Err(format!(
                "column {:?} has kind {:?}; gate_hook is only allowed on gate columns",
                col.id, col.kind
            ));
        }
        normalized.push(col);
    }

    if !normalized.iter().any(|c| c.kind == ColumnKind::Queue) {
        return Err("board must include at least one queue column".into());
    }
    if !normalized.iter().any(|c| c.kind == ColumnKind::Done) {
        return Err("board must include at least one done column".into());
    }

    for col in &normalized {
        if let Some(target) = &col.approve_to {
            if target == &col.id {
                return Err(format!(
                    "column {:?} approve_to cannot reference itself",
                    col.id
                ));
            }
            if !seen.contains(target) {
                return Err(format!(
                    "column {:?} approve_to references unknown column {target:?}",
                    col.id
                ));
            }
        }
        if let Some(target) = &col.bounce_to {
            if target == &col.id {
                return Err(format!(
                    "column {:?} bounce_to cannot reference itself",
                    col.id
                ));
            }
            if !seen.contains(target) {
                return Err(format!(
                    "column {:?} bounce_to references unknown column {target:?}",
                    col.id
                ));
            }
        }
    }

    Ok(normalized)
}

/// Detects a canonical `project_key` by reading `git remote get-url origin` on `root`
/// (or the first configured repository path) without mutating anything.
pub fn detect_project_key(root: &Path, manifest: &ProjectManifest) -> Option<String> {
    if let Some(key) = board_ops::read_origin_url(root).and_then(|u| normalize_git_remote_key(&u)) {
        return Some(key);
    }
    for repo in &manifest.repos {
        let repo_dir = resolve_manifest_repo_dir(root, Some(repo));
        if repo_dir == root {
            continue;
        }
        if let Some(key) =
            board_ops::read_origin_url(&repo_dir).and_then(|u| normalize_git_remote_key(&u))
        {
            return Some(key);
        }
    }
    None
}

pub(crate) fn effective_project_key(root: &Path, manifest: &ProjectManifest) -> Option<String> {
    if let Some(raw) = manifest
        .project_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(normalize_git_remote_key(raw).unwrap_or_else(|| raw.to_ascii_lowercase()));
    }
    detect_project_key(root, manifest)
}

/// Initializes `.flightdeck/{project.json, board.json, tasks/}` under `dir` from a preset
/// without overwriting any existing manifest or board file.
pub fn init_workspace(
    dir: &Path,
    preset: &str,
    name: Option<&str>,
    group: Option<&str>,
) -> Result<ProjectManifest, String> {
    let dir = expand_path(dir);
    if !dir.exists() {
        return Err(format!(
            "folder does not exist on this machine: {} (pick a local project folder)",
            dir.display()
        ));
    }
    if !dir.is_dir() {
        return Err(format!("not a directory: {}", dir.display()));
    }

    let default_name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            dir.file_name()
                .and_then(|n| n.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "workspace".into());

    let (mut manifest, board) = build_preset(preset, &default_name)?;
    let detected = detect_workspace(&dir);
    if !detected.repos.is_empty() {
        let default_merge = match manifest.isolation {
            IsolationMode::SharedTrunk => MergeStrategy::Trunk,
            IsolationMode::WorktreePr => {
                if detected.forge == ForgeKind::Gitlab {
                    MergeStrategy::Merge
                } else {
                    MergeStrategy::Squash
                }
            }
        };
        manifest.repos = detected
            .repos
            .into_iter()
            .map(|r| RepoSpec {
                name: r.name,
                path: r.path,
                target: r.default_branch,
                forge: r.forge,
                merge: default_merge,
                after: Vec::new(),
            })
            .collect();
    }
    if let Some(g) = group.map(str::trim).filter(|s| !s.is_empty()) {
        manifest.group = g.to_string();
    }
    manifest.project_key = detect_project_key(&dir, &manifest);

    let fd_dir = dir.join(".flightdeck");
    let tasks_dir = fd_dir.join("tasks");
    std::fs::create_dir_all(&tasks_dir)
        .map_err(|e| format!("cannot create {}: {e}", tasks_dir.display()))?;
    ensure_flightdeck_gitignore(&fd_dir)?;

    let project_path = fd_dir.join("project.json");
    let board_path = fd_dir.join("board.json");

    let final_manifest = if project_path.exists() {
        let text = std::fs::read_to_string(&project_path).map_err(|e| e.to_string())?;
        serde_json::from_str(&text)
            .map_err(|e| format!("invalid {}: {e}", project_path.display()))?
    } else {
        write_typed_json(&project_path, &manifest)?;
        ensure_git_info_exclude(&dir);
        manifest
    };

    if !board_path.exists() {
        write_typed_json(&board_path, &board)?;
    }

    Ok(final_manifest)
}

fn col_def(id: &str, name: &str, kind: ColumnKind) -> ColumnDef {
    ColumnDef {
        id: id.into(),
        name: name.into(),
        kind,
        playbook: String::new(),
        heavy_lock: false,
        diff_last_writer: false,
        requires_capability: None,
        ddl_lock: false,
        approve_label: None,
        approve_to: None,
        bounce_to: None,
        gate_hook: GateHook::None,
    }
}

fn build_preset(preset: &str, name: &str) -> Result<(ProjectManifest, BoardConfig), String> {
    let id = paths::safe_slug(name);
    let key = preset.trim();
    match key {
        "multi-repo-pr" | "bfg-strict" => {
            let mut po_gate = col_def("po_gate", "PO Gate", ColumnKind::Gate);
            po_gate.approve_label = Some("Lock Decision".into());
            po_gate.approve_to = Some("build".into());
            po_gate.bounce_to = Some("todo".into());

            let mut build = col_def("build", "Worktree Build", ColumnKind::Active);
            build.playbook = "worktree-build".into();

            let mut review = col_def("review", "Cross-Model Review", ColumnKind::Active);
            review.playbook = "gate-review".into();
            review.diff_last_writer = true;

            let mut lead_merge = col_def("lead_merge", "Lead Merge", ColumnKind::Gate);
            lead_merge.approve_label = Some("Approve & Merge".into());
            lead_merge.approve_to = Some("done".into());
            lead_merge.bounce_to = Some("build".into());

            let manifest = ProjectManifest {
                id: id.clone(),
                name: name.into(),
                group: "Company".into(),
                project_key: None,
                profile: None,
                isolation: IsolationMode::WorktreePr,
                tracker: TrackerKind::Local,
                mode_label: "Multi-repo · PR review".into(),
                scopes: vec!["api".into(), "web".into(), "mock".into(), "doc".into()],
                repos: vec![RepoSpec {
                    name: id,
                    path: ".".into(),
                    target: "main".into(),
                    forge: ForgeKind::Github,
                    merge: MergeStrategy::Squash,
                    after: vec![],
                }],
                max_attempts: default_max_attempts(),
                state_repo: None,
                sync_enabled: false,
                autopilot: false,
                orchestration_mode: None,
                coordinator_terminal: None,
                coordinator_tool: None,
                autopilot_tool: default_autopilot_tool(),
                autopilot_review_tool: default_review_tool(),
                autopilot_timeout_mins: default_timeout_mins(),
                autopilot_machine: None,
                autopilot_workers: None,
                allow_parallel_scopes: false,
                autopilot_skip_permissions: false,
                gh_repo: None,
                gh_label: None,
                id_prefix: None,
            };
            let board = BoardConfig {
                columns: vec![
                    col_def("todo", "Todo", ColumnKind::Queue),
                    po_gate,
                    build,
                    review,
                    lead_merge,
                    col_def("done", "Done", ColumnKind::Done),
                ],
            };
            Ok((manifest, board))
        }
        "multi-repo-mr" | "greennation-gitlab" => {
            let mut lanes = col_def("lanes", "Multi-Repo Lanes", ColumnKind::Active);
            lanes.playbook = "mr-lanes".into();
            lanes.ddl_lock = true;

            let mut qa = col_def("qa", "Cross-Review & QA", ColumnKind::Active);
            qa.playbook = "mr-qa".into();
            qa.diff_last_writer = true;
            qa.heavy_lock = true;

            let mut release_gate = col_def("release_gate", "Release Gate", ColumnKind::Gate);
            release_gate.approve_label = Some("Approve & Tag".into());
            release_gate.approve_to = Some("done".into());
            release_gate.bounce_to = Some("lanes".into());

            let manifest = ProjectManifest {
                id: id.clone(),
                name: name.into(),
                group: "Company".into(),
                project_key: None,
                profile: None,
                isolation: IsolationMode::WorktreePr,
                tracker: TrackerKind::Jira,
                mode_label: "Multi-repo · MR pipeline".into(),
                scopes: vec![
                    "api".into(),
                    "worker".into(),
                    "portal".into(),
                    "mobile".into(),
                    "infra".into(),
                ],
                repos: vec![RepoSpec {
                    name: id,
                    path: ".".into(),
                    target: "stg".into(),
                    forge: ForgeKind::Gitlab,
                    merge: MergeStrategy::Merge,
                    after: vec![],
                }],
                max_attempts: default_max_attempts(),
                state_repo: None,
                sync_enabled: false,
                autopilot: false,
                orchestration_mode: None,
                coordinator_terminal: None,
                coordinator_tool: None,
                autopilot_tool: default_autopilot_tool(),
                autopilot_review_tool: default_review_tool(),
                autopilot_timeout_mins: default_timeout_mins(),
                autopilot_machine: None,
                autopilot_workers: None,
                allow_parallel_scopes: false,
                autopilot_skip_permissions: false,
                gh_repo: None,
                gh_label: None,
                id_prefix: None,
            };
            let board = BoardConfig {
                columns: vec![
                    col_def("backlog", "Sprint Backlog", ColumnKind::Queue),
                    lanes,
                    qa,
                    release_gate,
                    col_def("done", "Released", ColumnKind::Done),
                ],
            };
            Ok((manifest, board))
        }
        "monorepo-ui" | "postluma-monolith" => {
            let mut design_gate = col_def("design_gate", "Spec / UI Gate", ColumnKind::Gate);
            design_gate.approve_label = Some("Approve Mock".into());
            design_gate.approve_to = Some("wt_build".into());
            design_gate.bounce_to = Some("open".into());

            let mut wt_build = col_def("wt_build", "Worktree Build", ColumnKind::Active);
            wt_build.playbook = "monorepo-worker".into();
            wt_build.ddl_lock = true;
            wt_build.requires_capability = Some("ios-sim".into());

            let mut interrogate = col_def("interrogate", "Interrogate", ColumnKind::Active);
            interrogate.playbook = "interrogate".into();
            interrogate.diff_last_writer = true;
            interrogate.heavy_lock = true;

            let mut merge_gate = col_def("merge_gate", "Owner Merge", ColumnKind::Gate);
            merge_gate.approve_label = Some("Merge to main".into());
            merge_gate.approve_to = Some("done".into());
            merge_gate.bounce_to = Some("wt_build".into());

            let manifest = ProjectManifest {
                id: id.clone(),
                name: name.into(),
                group: "Personal".into(),
                project_key: None,
                profile: None,
                isolation: IsolationMode::WorktreePr,
                tracker: TrackerKind::Local,
                mode_label: "Monorepo · UI check".into(),
                scopes: vec![
                    "be".into(),
                    "web".into(),
                    "mobile".into(),
                    "site".into(),
                    "security".into(),
                ],
                repos: vec![RepoSpec {
                    name: id,
                    path: ".".into(),
                    target: "main".into(),
                    forge: ForgeKind::Github,
                    merge: MergeStrategy::Merge,
                    after: vec![],
                }],
                max_attempts: default_max_attempts(),
                state_repo: None,
                sync_enabled: false,
                autopilot: false,
                orchestration_mode: None,
                coordinator_terminal: None,
                coordinator_tool: None,
                autopilot_tool: default_autopilot_tool(),
                autopilot_review_tool: default_review_tool(),
                autopilot_timeout_mins: default_timeout_mins(),
                autopilot_machine: None,
                autopilot_workers: None,
                allow_parallel_scopes: false,
                autopilot_skip_permissions: false,
                gh_repo: None,
                gh_label: None,
                id_prefix: None,
            };
            let board = BoardConfig {
                columns: vec![
                    col_def("open", "Open", ColumnKind::Queue),
                    design_gate,
                    wt_build,
                    interrogate,
                    merge_gate,
                    col_def("done", "Merged", ColumnKind::Done),
                ],
            };
            Ok((manifest, board))
        }
        "shared-trunk" | "shopms-trunk" => {
            let mut swarm = col_def("swarm", "Swarm Fix", ColumnKind::Active);
            swarm.playbook = "trunk-swarm".into();
            swarm.requires_capability = Some("ios-sim".into());

            let mut verify = col_def("verify", "Verify & E2E", ColumnKind::Active);
            verify.playbook = "trunk-verify".into();
            verify.diff_last_writer = true;
            verify.heavy_lock = true;

            let mut commit_gate = col_def("commit_gate", "Lead Commit Gate", ColumnKind::Gate);
            commit_gate.approve_label = Some("Commit & Close".into());
            commit_gate.approve_to = Some("closed".into());
            commit_gate.bounce_to = Some("swarm".into());

            let manifest = ProjectManifest {
                id: id.clone(),
                name: name.into(),
                group: "Personal".into(),
                project_key: None,
                profile: None,
                isolation: IsolationMode::SharedTrunk,
                tracker: TrackerKind::GithubIssues,
                mode_label: "Shared trunk · build lock".into(),
                scopes: vec![
                    "api".into(),
                    "web".into(),
                    "mobile".into(),
                    "finance".into(),
                ],
                repos: vec![RepoSpec {
                    name: id,
                    path: ".".into(),
                    target: "master".into(),
                    forge: ForgeKind::Github,
                    merge: MergeStrategy::Trunk,
                    after: vec![],
                }],
                max_attempts: default_max_attempts(),
                state_repo: None,
                sync_enabled: false,
                autopilot: false,
                orchestration_mode: None,
                coordinator_terminal: None,
                coordinator_tool: None,
                autopilot_tool: default_autopilot_tool(),
                autopilot_review_tool: default_review_tool(),
                autopilot_timeout_mins: default_timeout_mins(),
                autopilot_machine: None,
                autopilot_workers: None,
                allow_parallel_scopes: false,
                autopilot_skip_permissions: false,
                gh_repo: None,
                gh_label: None,
                id_prefix: None,
            };
            let board = BoardConfig {
                columns: vec![
                    col_def("ready", "Ready", ColumnKind::Queue),
                    swarm,
                    verify,
                    commit_gate,
                    col_def("closed", "Closed", ColumnKind::Done),
                ],
            };
            Ok((manifest, board))
        }
        "simple" | "default" | "" => {
            let mut gate = col_def("gate", "Review", ColumnKind::Gate);
            gate.approve_label = Some("Approve".into());
            gate.approve_to = Some("done".into());
            gate.bounce_to = Some("active".into());

            let manifest = ProjectManifest {
                id: id.clone(),
                name: name.into(),
                group: "Personal".into(),
                project_key: None,
                profile: None,
                isolation: IsolationMode::WorktreePr,
                tracker: TrackerKind::Local,
                mode_label: "Simple · worktree-pr".into(),
                scopes: vec!["be".into(), "fe".into()],
                repos: vec![RepoSpec {
                    name: id,
                    path: ".".into(),
                    target: "main".into(),
                    forge: ForgeKind::Local,
                    merge: MergeStrategy::Squash,
                    after: vec![],
                }],
                max_attempts: default_max_attempts(),
                state_repo: None,
                sync_enabled: false,
                autopilot: false,
                orchestration_mode: None,
                coordinator_terminal: None,
                coordinator_tool: None,
                autopilot_tool: default_autopilot_tool(),
                autopilot_review_tool: default_review_tool(),
                autopilot_timeout_mins: default_timeout_mins(),
                autopilot_machine: None,
                autopilot_workers: None,
                allow_parallel_scopes: false,
                autopilot_skip_permissions: false,
                gh_repo: None,
                gh_label: None,
                id_prefix: None,
            };
            let board = BoardConfig {
                columns: vec![
                    col_def("todo", "Todo", ColumnKind::Queue),
                    col_def("active", "Doing", ColumnKind::Active),
                    gate,
                    col_def("done", "Done", ColumnKind::Done),
                ],
            };
            Ok((manifest, board))
        }
        other => Err(format!("unknown board preset {other:?}")),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteSnapshot {
    pub context: Option<Value>,
    pub offline: bool,
}

#[derive(Default)]
struct StoreState {
    overlaps: HashMap<String, Vec<Overlap>>,
    remote_snapshots: HashMap<String, RemoteSnapshot>,
    sync_states: HashMap<String, SyncStateInfo>,
    fingerprint: Vec<(String, u64, u128)>,
}

/// Thread-safe multi-workspace board store backed by per-project `.flightdeck/` JSON files.
pub struct BoardStore {
    registry_path: PathBuf,
    machine_path: PathBuf,
    version: AtomicU64,
    on_change: Arc<dyn Fn() + Send + Sync>,
    state: Mutex<StoreState>,
}

impl BoardStore {
    /// Creates a new `BoardStore` sharing a change notification hook with the hub server.
    pub fn new(
        registry_path: PathBuf,
        machine_path: PathBuf,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<Self> {
        let initial_fp = compute_fingerprint(&registry_path, &machine_path);
        Arc::new(Self {
            registry_path,
            machine_path,
            version: AtomicU64::new(1),
            on_change,
            state: Mutex::new(StoreState {
                overlaps: HashMap::new(),
                remote_snapshots: HashMap::new(),
                sync_states: HashMap::new(),
                fingerprint: initial_fp,
            }),
        })
    }

    pub(crate) fn registry_path(&self) -> &Path {
        &self.registry_path
    }

    pub(crate) fn machine_path(&self) -> &Path {
        &self.machine_path
    }

    pub(crate) fn set_sync_state(&self, ws_id: &str, info: SyncStateInfo) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.sync_states.insert(ws_id.to_string(), info);
    }

    pub(crate) fn remote_snapshots_clone(&self) -> HashMap<String, RemoteSnapshot> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.remote_snapshots.clone()
    }

    /// Returns the monotonic board state version for subscriber push detection.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::SeqCst)
    }

    pub(crate) fn refresh_and_bump(&self) {
        let fp = compute_fingerprint(&self.registry_path, &self.machine_path);
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.fingerprint = fp;
        }
        self.version.fetch_add(1, Ordering::SeqCst);
        (self.on_change)();
    }

    /// Scans `machine.json`, `workspaces.json`, `heavy_lock`, and registered `.flightdeck/` mtimes;
    /// bumps version and fires `on_change` when external edits occurred.
    pub fn check_hot_reload(&self) -> bool {
        let next_fp = compute_fingerprint(&self.registry_path, &self.machine_path);
        let changed = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.fingerprint != next_fp {
                st.fingerprint = next_fp;
                true
            } else {
                false
            }
        };
        if changed {
            self.version.fetch_add(1, Ordering::SeqCst);
            (self.on_change)();
        }
        changed
    }

    /// Initializes `.flightdeck/` in `dir` from `preset` and registers it in `workspaces.json`.
    pub fn init_and_register(
        &self,
        dir: &Path,
        preset: &str,
        name: Option<&str>,
        group: Option<&str>,
    ) -> Result<ProjectManifest, String> {
        let manifest = init_workspace(dir, preset, name, group)?;
        self.register_workspace(dir)?;
        Ok(manifest)
    }

    /// Registers an initialized workspace directory in `workspaces.json`.
    pub fn register_workspace(&self, dir: &Path) -> Result<WorkspaceEntry, String> {
        let dir = expand_path(dir);
        if !dir.is_dir() {
            return Err(format!(
                "workspace folder does not exist: {}",
                dir.display()
            ));
        }
        let manifest = load_manifest(&dir)?;
        let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
        let project_key = effective_project_key(&canonical, &manifest);
        let entry = WorkspaceEntry {
            id: manifest.id,
            root: canonical.to_string_lossy().into_owned(),
            machine: None,
            remote_ws_id: None,
            project_key,
        };

        {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut reg = machine::load_registry_from(&self.registry_path);
            if let Some(conflict) = reg
                .workspaces
                .iter()
                .find(|w| w.id == entry.id && (w.machine.is_some() || w.root != entry.root))
            {
                return Err(format!(
                    "workspace id {:?} is already registered at {}",
                    entry.id, conflict.root
                ));
            }
            if let Some(slot) = reg
                .workspaces
                .iter_mut()
                .find(|w| w.machine.is_none() && w.root == entry.root)
            {
                *slot = entry.clone();
            } else {
                reg.workspaces.push(entry.clone());
            }
            machine::save_registry_to(&self.registry_path, &reg)?;
        }
        self.refresh_and_bump();
        Ok(entry)
    }

    /// Removes a workspace from `workspaces.json` (leaves `.flightdeck/` files on disk intact).
    pub fn unregister_workspace(&self, ws_id: &str) -> Result<(), String> {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut reg = machine::load_registry_from(&self.registry_path);
            let before = reg.workspaces.len();
            reg.workspaces.retain(|w| w.id != ws_id);
            if reg.workspaces.len() == before {
                return Err(format!("workspace {ws_id:?} is not registered"));
            }
            machine::save_registry_to(&self.registry_path, &reg)?;
            st.overlaps.remove(ws_id);
            st.remote_snapshots.remove(ws_id);
            st.sync_states.remove(ws_id);
        }
        self.refresh_and_bump();
        Ok(())
    }

    /// Seeds 4 sanitized demo workspaces strictly under `paths::cache_dir().join("demo")`
    /// and registers them without touching any real user directories.
    pub fn init_demo(&self) -> Result<Vec<String>, String> {
        let demo_ids = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut reg = machine::load_registry_from(&self.registry_path);
            let demo_root = demo_root_dir();

            let mut existing_demo_ids = Vec::new();
            reg.workspaces.retain(|w| {
                if is_under_demo_root(Path::new(&w.root)) {
                    existing_demo_ids.push(w.id.clone());
                    false
                } else {
                    true
                }
            });
            for id in existing_demo_ids {
                st.overlaps.remove(&id);
            }

            let specs = demo_workspace_specs();
            for spec in &specs {
                if let Some(conflict) = reg.workspaces.iter().find(|w| w.id == spec.id) {
                    return Err(format!(
                        "cannot init demo: workspace id {:?} is already registered at {}",
                        spec.id, conflict.root
                    ));
                }
            }

            if demo_root.exists() {
                std::fs::remove_dir_all(&demo_root)
                    .map_err(|e| format!("failed to reset {}: {e}", demo_root.display()))?;
            }
            std::fs::create_dir_all(&demo_root)
                .map_err(|e| format!("failed to create {}: {e}", demo_root.display()))?;

            let mut seeded_ids = Vec::with_capacity(specs.len());
            for spec in specs {
                let ws_dir = demo_root.join(spec.id);
                let tasks_dir = ws_dir.join(".flightdeck/tasks");
                std::fs::create_dir_all(&tasks_dir)
                    .map_err(|e| format!("failed to create {}: {e}", tasks_dir.display()))?;
                write_typed_json(&ws_dir.join(".flightdeck/project.json"), &spec.manifest)?;
                write_typed_json(&ws_dir.join(".flightdeck/board.json"), &spec.board)?;
                for card in &spec.cards {
                    write_card(&ws_dir, card)?;
                }
                let canonical = std::fs::canonicalize(&ws_dir).unwrap_or(ws_dir);
                reg.workspaces.push(WorkspaceEntry {
                    id: spec.id.to_string(),
                    root: canonical.to_string_lossy().into_owned(),
                    machine: None,
                    remote_ws_id: None,
                    project_key: None,
                });
                seeded_ids.push(spec.id.to_string());
            }

            machine::save_registry_to(&self.registry_path, &reg)?;
            seeded_ids
        };
        self.refresh_and_bump();
        Ok(demo_ids)
    }

    /// Unregisters any workspace rooted under `paths::cache_dir().join("demo")` and removes that folder.
    pub fn clear_demo(&self) -> Result<(), String> {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut reg = machine::load_registry_from(&self.registry_path);
            let mut removed = Vec::new();
            reg.workspaces.retain(|w| {
                if is_under_demo_root(Path::new(&w.root)) {
                    removed.push(w.id.clone());
                    false
                } else {
                    true
                }
            });
            for id in &removed {
                st.overlaps.remove(id);
            }
            if !removed.is_empty() {
                machine::save_registry_to(&self.registry_path, &reg)?;
            }
            let demo_root = demo_root_dir();
            if demo_root.exists() {
                std::fs::remove_dir_all(&demo_root)
                    .map_err(|e| format!("failed to remove {}: {e}", demo_root.display()))?;
            }
        }
        self.refresh_and_bump();
        Ok(())
    }

    /// Creates a new card in `ws_id` and persists it atomically to `.flightdeck/tasks/<id>.json`.
    pub fn create_card(
        &self,
        ws_id: &str,
        id: Option<&str>,
        title: &str,
        col: Option<&str>,
        scopes: Vec<String>,
        body: Option<&str>,
    ) -> Result<Card, String> {
        let title = title.trim();
        if title.is_empty() {
            return Err("card title must not be empty".into());
        }
        let custom_id = match id.filter(|s| !s.is_empty()) {
            Some(raw) => {
                validate_card_id(raw)?;
                Some(raw.to_string())
            }
            None => None,
        };
        let brief: Vec<String> = body
            .map(|text| {
                text.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let card = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let manifest = load_manifest(&root)?;
            let board = load_board(&root)?;
            if board.columns.is_empty() {
                return Err(format!("workspace {ws_id:?} has no columns"));
            }
            let target_col = match col.map(str::trim).filter(|s| !s.is_empty()) {
                Some(c) => {
                    if !board.columns.iter().any(|col_def| col_def.id == c) {
                        return Err(format!("unknown column {c:?} in workspace {ws_id:?}"));
                    }
                    c.to_string()
                }
                None => board
                    .columns
                    .iter()
                    .find(|c| c.kind == ColumnKind::Queue)
                    .unwrap_or(&board.columns[0])
                    .id
                    .clone(),
            };
            let existing = load_cards(&root);
            let card_id = match custom_id {
                Some(cid) => {
                    let fname = safe_card_filename(&cid);
                    let path = root.join(".flightdeck/tasks").join(format!("{fname}.json"));
                    if existing.iter().any(|c| c.id.eq_ignore_ascii_case(&cid)) || path.exists() {
                        return Err(format!(
                            "card {cid:?} already exists in workspace {ws_id:?}"
                        ));
                    }
                    cid
                }
                None => next_card_id(&root, &manifest, &existing),
            };
            let machine_cfg = machine::load_machine_from(&self.machine_path);
            let now = paths::now_ms();
            let card = Card {
                id: card_id,
                title: title.to_string(),
                col: target_col,
                scopes: scopes
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
                needs: Vec::new(),
                owner_machine: Some(machine_cfg.machine_id),
                attempt_epoch: 1,
                last_writer_model: None,
                head_sha: None,
                stale_evidence: false,
                hold_reason: None,
                tracks: Vec::new(),
                evidence: Vec::new(),
                screenshots: Vec::new(),
                decisions: Vec::new(),
                asks: Vec::new(),
                brief,
                steps: Vec::new(),
                external_ref: None,
                summary_changed: None,
                summary_verified: None,
                summary_risk: None,
                started_at_ms: None,
                last_activity_ms: None,
                created_at_ms: Some(now),
                updated_at_ms: Some(now),
                priority: 0,
            };
            write_card(&root, &card)?;
            card
        };
        self.refresh_and_bump();
        Ok(card)
    }

    /// Validates 1..=25 `BatchCardInput` items, allocates monotonic sequential IDs where omitted,
    /// writes all cards atomically, and refreshes the board once.
    pub fn create_cards_batch(
        &self,
        ws_id: &str,
        items: Vec<BatchCardInput>,
    ) -> Result<Vec<Card>, String> {
        if items.is_empty() {
            return Err("batch must include at least 1 card".into());
        }
        if items.len() > 25 {
            return Err(format!(
                "batch cannot exceed 25 cards at once (got {})",
                items.len()
            ));
        }

        let created = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let manifest = load_manifest(&root)?;
            let board = load_board(&root)?;
            if board.columns.is_empty() {
                return Err(format!("workspace {ws_id:?} has no columns"));
            }
            let default_col = board
                .columns
                .iter()
                .find(|c| c.kind == ColumnKind::Queue)
                .unwrap_or(&board.columns[0])
                .id
                .clone();
            let machine_cfg = machine::load_machine_from(&self.machine_path);
            let mut working_existing = load_cards(&root);
            let mut staged = Vec::with_capacity(items.len());

            for (idx, item) in items.into_iter().enumerate() {
                let title = item.title.trim();
                if title.is_empty() {
                    return Err(format!("batch item #{idx} title must not be empty"));
                }
                let target_col = match item.col.as_deref().map(str::trim).filter(|s| !s.is_empty())
                {
                    Some(c) => {
                        if !board.columns.iter().any(|col_def| col_def.id == c) {
                            return Err(format!(
                                "batch item #{idx}: unknown column {c:?} in workspace {ws_id:?}"
                            ));
                        }
                        c.to_string()
                    }
                    None => default_col.clone(),
                };
                let card_id = match item.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(raw) => {
                        validate_card_id(raw)?;
                        let fname = safe_card_filename(raw);
                        let path = root.join(".flightdeck/tasks").join(format!("{fname}.json"));
                        if working_existing
                            .iter()
                            .any(|c| c.id.eq_ignore_ascii_case(raw))
                            || path.exists()
                        {
                            return Err(format!(
                                "card {raw:?} already exists in workspace {ws_id:?}"
                            ));
                        }
                        raw.to_string()
                    }
                    None => next_card_id(&root, &manifest, &working_existing),
                };

                let mut decisions = Vec::with_capacity(item.decisions.len());
                for mut dec in item.decisions {
                    dec.id = dec.id.trim().to_string();
                    dec.title = dec.title.trim().to_string();
                    if dec.id.is_empty() || dec.title.is_empty() {
                        return Err(format!(
                            "batch item #{idx}: decision id and title must not be empty"
                        ));
                    }
                    decisions.push(dec);
                }

                let now = paths::now_ms();
                let card = Card {
                    id: card_id,
                    title: title.to_string(),
                    col: target_col,
                    scopes: item
                        .scopes
                        .into_iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                    needs: item
                        .needs
                        .into_iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                    owner_machine: Some(machine_cfg.machine_id.clone()),
                    attempt_epoch: 1,
                    last_writer_model: None,
                    head_sha: None,
                    stale_evidence: false,
                    hold_reason: None,
                    tracks: Vec::new(),
                    evidence: Vec::new(),
                    screenshots: Vec::new(),
                    decisions,
                    asks: Vec::new(),
                    brief: item
                        .brief
                        .into_iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                    steps: Vec::new(),
                    external_ref: non_empty_opt(item.external_ref),
                    summary_changed: None,
                    summary_verified: None,
                    summary_risk: None,
                    started_at_ms: None,
                    last_activity_ms: None,
                    created_at_ms: Some(now),
                    updated_at_ms: Some(now),
                    priority: item.priority,
                };
                working_existing.push(card.clone());
                staged.push(card);
            }

            let tasks_dir = root.join(".flightdeck/tasks");
            let mut prepared: Vec<(PathBuf, Vec<u8>)> = Vec::with_capacity(staged.len());
            for card in &staged {
                let path = tasks_dir.join(format!("{}.json", safe_card_filename(&card.id)));
                if path.exists() {
                    return Err(format!(
                        "task file {} already exists on disk",
                        path.display()
                    ));
                }
                let bytes = serde_json::to_vec_pretty(card).map_err(|e| e.to_string())?;
                prepared.push((path, bytes));
            }
            let mut written_paths: Vec<PathBuf> = Vec::with_capacity(prepared.len());
            for (path, bytes) in prepared {
                if let Err(e) = paths::write_atomic(&path, &bytes) {
                    for prev in written_paths {
                        let _ = std::fs::remove_file(prev);
                    }
                    return Err(format!("failed to write {}: {e}", path.display()));
                }
                written_paths.push(path);
            }
            staged
        };
        self.refresh_and_bump();
        Ok(created)
    }

    /// Records a worker verdict (`"pass"` or `"fail"`), updating activity timestamp, optional PO summary
    /// lines, `head_sha`, and `evidence`. Refuses held cards; on `"fail"`, bounces with circuit-breaker
    /// checks; on `"pass"`, advances an `Active` card by one column without self-approving or bypassing a `Gate`.
    pub fn report_worker_result(
        &self,
        ws_id: &str,
        card_id: &str,
        report: WorkerReport,
    ) -> Result<Card, String> {
        let verdict_norm = report.verdict.trim().to_ascii_lowercase();
        if !matches!(verdict_norm.as_str(), "pass" | "fail") {
            return Err(format!(
                "invalid verdict {:?} (expected \"pass\" or \"fail\")",
                report.verdict
            ));
        }

        let sha = report
            .head_sha
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(s) = sha
            && !is_valid_commit_sha(s)
        {
            return Err(format!(
                "invalid head_sha {s:?} (expected 4-64 hex characters)"
            ));
        }

        let cleaned_evidence = match report.evidence {
            Some(ev) => {
                let mut out = Vec::with_capacity(ev.len());
                for mut b in ev {
                    b.text = b.text.trim().to_string();
                    if b.text.is_empty() {
                        return Err("evidence badge text must not be empty".into());
                    }
                    out.push(b);
                }
                Some(out)
            }
            None => None,
        };

        let card = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let manifest = load_manifest(&root)?;
            let board = load_board(&root)?;
            let (mut card, path) = load_card_with_path(&root, card_id)?;

            if let Some(reason) = card
                .hold_reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Err(format!(
                    "card {card_id:?} is on hold ({reason}); a human must resume it before reporting results"
                ));
            }

            let now = paths::now_ms();
            card.last_activity_ms = Some(now);
            card.updated_at_ms = Some(now);
            if let Some(s) = report
                .summary_changed
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                card.summary_changed = Some(s.to_string());
            }
            if let Some(s) = report
                .summary_verified
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                card.summary_verified = Some(s.to_string());
            }
            if let Some(s) = report
                .summary_risk
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                card.summary_risk = Some(s.to_string());
            }
            if let Some(s) = sha {
                card.head_sha = Some(s.to_string());
            }
            if let Some(ref ev) = cleaned_evidence {
                card.evidence = ev.clone();
            }

            if effective_orchestration_mode(&manifest) == OrchestrationMode::Coordinator {
                let cur_col_name = board
                    .columns
                    .iter()
                    .find(|c| c.id == card.col)
                    .map(|c| c.name.as_str())
                    .unwrap_or(&card.col);
                if verdict_norm == "pass" {
                    let has_failing_badge = cleaned_evidence
                        .as_ref()
                        .is_some_and(|ev| ev.iter().any(|b| !b.ok));
                    let has_valid_passing_proof = !has_failing_badge
                        && (sha.is_some()
                            || cleaned_evidence.as_ref().is_some_and(|ev| !ev.is_empty()));
                    if has_valid_passing_proof {
                        card.stale_evidence = false;
                    }
                }
                let from_terminal = card
                    .tracks
                    .iter()
                    .rev()
                    .find(|t| t.status == "active")
                    .and_then(|t| t.terminal.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                for track in &mut card.tracks {
                    if track.status == "active" {
                        track.status = "reported".into();
                    }
                }
                let sha_suffix = card
                    .head_sha
                    .as_deref()
                    .map(|s| format!(" (sha {s})"))
                    .unwrap_or_default();
                let detail = card
                    .summary_changed
                    .as_deref()
                    .or_else(|| {
                        report
                            .summary
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or(&card.title)
                    .to_string();
                let step_summary = report
                    .summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| detail.clone());
                card.steps.push(CardStep {
                    name: if verdict_norm == "pass" {
                        "Worker reported".into()
                    } else {
                        "Worker reported fail".into()
                    },
                    status: if verdict_norm == "pass" {
                        "ok".into()
                    } else {
                        "rejected".into()
                    },
                    summary: step_summary,
                    dur: String::new(),
                    log: format!(
                        "Awaiting Coordinator in {cur_col_name} ({verdict_norm}){sha_suffix}"
                    ),
                });
                write_typed_json(&path, &card)?;
                let _ = append_coord_event(
                    &root,
                    "worker_done",
                    &card.id,
                    format!("{verdict_norm}: {detail}"),
                    from_terminal,
                    None,
                    now,
                );
                card
            } else {
                if verdict_norm == "fail" {
                    apply_bounce_to_card(&manifest, &board, &mut card, report.summary.as_deref())?;
                } else {
                    let cur_idx = board
                        .columns
                        .iter()
                        .position(|c| c.id == card.col)
                        .ok_or_else(|| {
                            format!("card {card_id:?} is in unknown column {:?}", card.col)
                        })?;
                    let cur_col = &board.columns[cur_idx];
                    let has_failing_badge = cleaned_evidence
                        .as_ref()
                        .is_some_and(|ev| ev.iter().any(|b| !b.ok));
                    let has_valid_passing_proof = !has_failing_badge
                        && (sha.is_some()
                            || cleaned_evidence.as_ref().is_some_and(|ev| !ev.is_empty()));
                    if has_valid_passing_proof {
                        card.stale_evidence = false;
                    }

                    let sha_suffix = card
                        .head_sha
                        .as_deref()
                        .map(|s| format!(" (sha {s})"))
                        .unwrap_or_default();
                    let step_summary = report
                        .summary
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("Passed in {}", cur_col.name));

                    if cur_col.kind == ColumnKind::Active
                        && let Some(next_col) = board.columns.get(cur_idx + 1)
                    {
                        let next_track_status = if next_col.kind == ColumnKind::Done {
                            "done"
                        } else {
                            "review"
                        };
                        for track in &mut card.tracks {
                            if track.status == "active" {
                                track.status = next_track_status.into();
                            }
                        }
                        card.col = next_col.id.clone();
                        card.steps.push(CardStep {
                            name: "Worker passed".into(),
                            status: "ok".into(),
                            summary: step_summary,
                            dur: String::new(),
                            log: format!("{} -> {}{}", cur_col.name, next_col.id, sha_suffix),
                        });
                    } else {
                        card.steps.push(CardStep {
                            name: "Worker verified".into(),
                            status: "ok".into(),
                            summary: step_summary,
                            dur: String::new(),
                            log: format!("Verified in {}{}", cur_col.name, sha_suffix),
                        });
                    }
                }

                write_typed_json(&path, &card)?;
                card
            }
        };
        self.refresh_and_bump();
        Ok(card)
    }

    /// Saves editable fields on an existing `Card` atomically to `.flightdeck/tasks/<id>.json`.
    /// Rejects mutations to protected lifecycle fields (`col`, `hold_reason`, `attempt_epoch`,
    /// `stale_evidence`, and picked/existing decisions).
    pub fn save_card(&self, ws_id: &str, card: &Card) -> Result<(), String> {
        validate_card_id(&card.id)?;
        {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let (existing, path) = load_card_with_path(&root, &card.id)?;
            if card.col != existing.col {
                return Err("save_card cannot change col; use move, approve, or bounce".into());
            }
            if card.hold_reason != existing.hold_reason {
                return Err("save_card cannot change hold_reason; use resume".into());
            }
            if card.attempt_epoch != existing.attempt_epoch {
                return Err("save_card cannot change attempt_epoch".into());
            }
            if card.stale_evidence != existing.stale_evidence {
                return Err("save_card cannot change stale_evidence; use revalidate".into());
            }
            for old_dec in &existing.decisions {
                match card.decisions.iter().find(|d| d.id == old_dec.id) {
                    None => {
                        return Err(format!("save_card cannot remove decision {:?}", old_dec.id));
                    }
                    Some(new_dec) if new_dec.picked != old_dec.picked => {
                        return Err(format!(
                            "save_card cannot change picked choice on decision {:?}; use approve",
                            old_dec.id
                        ));
                    }
                    Some(_) => {}
                }
            }
            let mut next_card = card.clone();
            if next_card.created_at_ms.is_none() {
                next_card.created_at_ms = existing.created_at_ms;
            }
            next_card.updated_at_ms = Some(paths::now_ms());
            write_typed_json(&path, &next_card)?;
        }
        self.refresh_and_bump();
        Ok(())
    }

    /// Moves an existing card to `to_col`, enforcing human-gate non-bypass rules for agents.
    pub fn move_card_as(
        &self,
        ws_id: &str,
        card_id: &str,
        to_col: &str,
        actor: Actor,
    ) -> Result<Card, String> {
        let card = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let board = load_board(&root)?;
            let target_idx = board
                .columns
                .iter()
                .position(|c| c.id == to_col)
                .ok_or_else(|| format!("unknown column {to_col:?} in workspace {ws_id:?}"))?;
            let target_col = &board.columns[target_idx];
            let (mut card, path) = load_card_with_path(&root, card_id)?;
            let cur_idx = board.columns.iter().position(|c| c.id == card.col);

            if actor == Actor::Agent && target_col.kind == ColumnKind::Done {
                let in_gate = cur_idx
                    .and_then(|i| board.columns.get(i))
                    .is_some_and(|c| c.kind == ColumnKind::Gate);
                let crosses_gate = cur_idx.is_some_and(|ci| {
                    ci < target_idx
                        && board.columns[(ci + 1)..target_idx]
                            .iter()
                            .any(|c| c.kind == ColumnKind::Gate)
                });
                if in_gate || crosses_gate {
                    return Err("agents cannot bypass a human gate directly into done".into());
                }
            }

            if card.col != to_col {
                let next_status = if target_col.kind == ColumnKind::Done {
                    "done"
                } else {
                    "review"
                };
                for track in &mut card.tracks {
                    if track.status == "reported" {
                        track.status = next_status.into();
                    }
                }
            }

            card.col = to_col.to_string();
            card.updated_at_ms = Some(paths::now_ms());
            write_typed_json(&path, &card)?;
            card
        };
        self.refresh_and_bump();
        Ok(card)
    }

    /// Approves a card at a gate, enforcing actor guardrails, stale-evidence/hold checks,
    /// decision picks, optional bounded `GateHook` execution (before advancing), and advancement to `approve_to`.
    pub fn approve_card_with_hook(
        &self,
        ws_id: &str,
        card_id: &str,
        picked_decisions: HashMap<String, usize>,
        actor: Actor,
        run_hook: bool,
    ) -> Result<(Card, Option<GateHookResult>), String> {
        let (root, manifest, cur_col, snapshot_card, next_col, machine_cfg) = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let manifest = load_manifest(&root)?;
            let board = load_board(&root)?;
            let (card, _path) = load_card_with_path(&root, card_id)?;

            let cur_idx = board
                .columns
                .iter()
                .position(|c| c.id == card.col)
                .ok_or_else(|| format!("card {card_id:?} is in unknown column {:?}", card.col))?;
            let cur_col = &board.columns[cur_idx];

            if actor == Actor::Agent && cur_col.kind == ColumnKind::Gate {
                return Err(
                    "human gate requires human approval; agents cannot self-approve".into(),
                );
            }

            if card.stale_evidence {
                return Err(format!(
                    "card {card_id:?} has stale evidence (epoch {}); revalidate before approving",
                    card.attempt_epoch
                ));
            }

            let has_pending_decisions = card.decisions.iter().any(|d| d.picked.is_none());
            let active_hold = card
                .hold_reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());

            if !has_pending_decisions && let Some(reason) = active_hold {
                return Err(format!("card {card_id:?} is on hold: {reason}"));
            }

            if has_pending_decisions {
                for dec in &card.decisions {
                    if let Some(&idx) = picked_decisions.get(&dec.id) {
                        if dec.options.get(idx).is_none() {
                            return Err(format!(
                                "invalid option index {idx} for decision {:?}",
                                dec.id
                            ));
                        }
                    } else if dec.picked.is_none() {
                        return Err(format!(
                            "decision {:?} ({}) requires a selection before approval",
                            dec.id, dec.title
                        ));
                    }
                }
            }

            let next_col = cur_col
                .approve_to
                .as_deref()
                .filter(|id| board.columns.iter().any(|c| c.id == *id))
                .map(str::to_string)
                .or_else(|| board.columns.get(cur_idx + 1).map(|c| c.id.clone()))
                .ok_or_else(|| {
                    format!("column {:?} has no next column to approve into", cur_col.id)
                })?;

            let machine_cfg = machine::load_machine_from(&self.machine_path);
            (root, manifest, cur_col.clone(), card, next_col, machine_cfg)
        };

        let hook_outcome =
            if run_hook && actor == Actor::Human && cur_col.gate_hook != GateHook::None {
                Some(execute_gate_hook(
                    &root,
                    &manifest,
                    &machine_cfg,
                    &snapshot_card,
                    cur_col.gate_hook,
                )?)
            } else {
                None
            };

        let (card, hook_result) = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let (mut card, path) = load_card_with_path(&root, card_id)?;
            if card.col != snapshot_card.col || card.attempt_epoch != snapshot_card.attempt_epoch {
                return Err(format!(
                    "card {card_id:?} changed concurrently during approval"
                ));
            }

            let has_pending_decisions = card.decisions.iter().any(|d| d.picked.is_none());
            if has_pending_decisions {
                for dec in &mut card.decisions {
                    if let Some(&idx) = picked_decisions.get(&dec.id) {
                        let opt = dec.options.get(idx).ok_or_else(|| {
                            format!("invalid option index {idx} for decision {:?}", dec.id)
                        })?;
                        dec.picked = Some(idx);
                        card.brief
                            .push(format!("Decision [{}]: {}", dec.id, opt.title));
                    }
                }
                card.hold_reason = None;
            }

            let hook_result = match hook_outcome {
                Some((hr, updated_sha)) => {
                    if let Some(sha) = updated_sha {
                        card.head_sha = Some(sha);
                    }
                    card.steps.push(CardStep {
                        name: "Gate hook".into(),
                        status: "ok".into(),
                        summary: hr.summary.clone(),
                        dur: String::new(),
                        log: hr.detail.clone(),
                    });
                    Some(hr)
                }
                None => None,
            };

            let label = cur_col
                .approve_label
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Approved");
            card.steps.push(CardStep {
                name: label.to_string(),
                status: "ok".into(),
                summary: format!("{} -> {next_col}", cur_col.name),
                dur: String::new(),
                log: format!(
                    "Approved at epoch {}{}",
                    card.attempt_epoch,
                    card.head_sha
                        .as_deref()
                        .map(|s| format!(" (sha {s})"))
                        .unwrap_or_default()
                ),
            });
            card.col = next_col;
            card.updated_at_ms = Some(paths::now_ms());
            write_typed_json(&path, &card)?;
            (card, hook_result)
        };
        self.refresh_and_bump();
        Ok((card, hook_result))
    }

    /// Bounces a card back from review/gate: preserves tracks/worktrees, increments `attempt_epoch`,
    /// marks `stale_evidence = true`, triggers loop circuit breaker at `manifest.max_attempts`,
    /// and moves to `bounce_to` or the first `Active` column.
    pub fn bounce_card(
        &self,
        ws_id: &str,
        card_id: &str,
        note: Option<&str>,
    ) -> Result<Card, String> {
        let card = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let manifest = load_manifest(&root)?;
            let board = load_board(&root)?;
            let (mut card, path) = load_card_with_path(&root, card_id)?;
            apply_bounce_to_card(&manifest, &board, &mut card, note)?;
            card.updated_at_ms = Some(paths::now_ms());
            write_typed_json(&path, &card)?;
            card
        };
        self.refresh_and_bump();
        Ok(card)
    }

    /// Revalidates a card with a valid hex commit SHA and/or passing evidence badges.
    /// Clears `stale_evidence`, updates `head_sha` if provided, replaces `evidence` if provided
    /// (or marks existing badges `ok = true` when omitted), and appends a `"Checks re-verified"` step.
    pub fn revalidate_card_opt(
        &self,
        ws_id: &str,
        card_id: &str,
        head_sha: Option<&str>,
        evidence: Option<Vec<EvidenceBadge>>,
        summary: Option<&str>,
    ) -> Result<Card, String> {
        let sha = head_sha.map(str::trim).filter(|s| !s.is_empty());
        if let Some(s) = sha
            && !is_valid_commit_sha(s)
        {
            return Err(format!(
                "invalid head_sha {s:?} (expected 4-64 hex characters)"
            ));
        }
        let cleaned_evidence = match evidence {
            Some(ev) => {
                let mut out = Vec::with_capacity(ev.len());
                for mut b in ev {
                    b.text = b.text.trim().to_string();
                    if b.text.is_empty() {
                        return Err("evidence badge text must not be empty".into());
                    }
                    if !b.ok {
                        return Err(format!(
                            "cannot revalidate with failing evidence badge {:?}",
                            b.text
                        ));
                    }
                    out.push(b);
                }
                if out.is_empty() { None } else { Some(out) }
            }
            None => None,
        };
        if sha.is_none() && cleaned_evidence.is_none() {
            return Err(
                "revalidate requires a commit head_sha or at least one passing evidence badge"
                    .into(),
            );
        }

        let card = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let (mut card, path) = load_card_with_path(&root, card_id)?;
            if let Some(s) = sha {
                card.head_sha = Some(s.to_string());
            }
            card.stale_evidence = false;
            match cleaned_evidence {
                Some(ev) => card.evidence = ev,
                None => {
                    for badge in &mut card.evidence {
                        badge.ok = true;
                    }
                }
            }
            let step_summary = summary
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    card.head_sha
                        .as_deref()
                        .map(|s| format!("Verified at {s}"))
                        .unwrap_or_else(|| "Checks re-verified".into())
                });
            card.steps.push(CardStep {
                name: "Checks re-verified".into(),
                status: "ok".into(),
                summary: step_summary,
                dur: String::new(),
                log: format!(
                    "Cleared stale_evidence at epoch {}{}",
                    card.attempt_epoch,
                    card.head_sha
                        .as_deref()
                        .map(|s| format!(" (sha {s})"))
                        .unwrap_or_default()
                ),
            });
            card.updated_at_ms = Some(paths::now_ms());
            write_typed_json(&path, &card)?;
            card
        };
        self.refresh_and_bump();
        Ok(card)
    }

    /// Deletes a card file from `.flightdeck/tasks/` and writes a durable tombstone to
    /// `.flightdeck/tombstones.json` so state sync propagates the deletion (human-only).
    pub fn delete_card(&self, ws_id: &str, card_id: &str, actor: Actor) -> Result<(), String> {
        if actor == Actor::Agent {
            return Err(
                "deleting a card requires human approval; agents cannot delete cards".into(),
            );
        }
        {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let (card, path) = load_card_with_path(&root, card_id)?;
            std::fs::remove_file(&path)
                .map_err(|e| format!("failed to delete {}: {e}", path.display()))?;
            state_sync::record_local_tombstone(&root, &card.id, paths::now_ms())?;
        }
        self.refresh_and_bump();
        Ok(())
    }

    /// Clears `hold_reason` on a card and appends a `"Resumed"` step (human-only).
    pub fn resume_card(&self, ws_id: &str, card_id: &str, actor: Actor) -> Result<Card, String> {
        if actor == Actor::Agent {
            return Err(
                "resuming a held card requires human approval; agents cannot clear holds".into(),
            );
        }
        let card = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let (mut card, path) = load_card_with_path(&root, card_id)?;
            let prev_hold = card.hold_reason.take();
            card.steps.push(CardStep {
                name: "Resumed".into(),
                status: "ok".into(),
                summary: "Hold cleared".into(),
                dur: String::new(),
                log: prev_hold
                    .map(|h| format!("Cleared hold: {h}"))
                    .unwrap_or_else(|| "Resumed card".into()),
            });
            card.updated_at_ms = Some(paths::now_ms());
            write_typed_json(&path, &card)?;
            card
        };
        self.refresh_and_bump();
        Ok(card)
    }

    /// Validates columns under v0.3 bounds and actor policy; when `dry_run` is true, returns validated columns without writing.
    pub fn save_columns_checked(
        &self,
        ws_id: &str,
        columns: Vec<ColumnDef>,
        dry_run: bool,
        actor: Actor,
    ) -> Result<Vec<ColumnDef>, String> {
        let normalized = validate_columns(&columns)?;
        let seen: HashSet<&str> = normalized.iter().map(|c| c.id.as_str()).collect();
        let fallback = normalized
            .iter()
            .find(|c| c.kind == ColumnKind::Queue)
            .unwrap_or(&normalized[0])
            .id
            .clone();

        {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            if actor == Actor::Agent {
                let existing = load_board(&root)?;
                enforce_agent_column_policy(&existing.columns, &normalized)?;
            }
            if dry_run {
                return Ok(normalized);
            }
            for (mut card, path) in load_cards_with_paths(&root) {
                if !seen.contains(card.col.as_str()) {
                    card.col = fallback.clone();
                    card.updated_at_ms = Some(paths::now_ms());
                    write_typed_json(&path, &card)?;
                }
            }
            let board_path = root.join(".flightdeck/board.json");
            write_typed_json(
                &board_path,
                &BoardConfig {
                    columns: normalized.clone(),
                },
            )?;
        }
        self.refresh_and_bump();
        Ok(normalized)
    }

    /// Applies a bounded `ProjectPatch` to `ws_id`'s manifest (never mutating `id` or `profile`,
    /// and blocking agents from raising `max_attempts`). When `dry_run` is true, validates without writing.
    pub fn patch_project(
        &self,
        ws_id: &str,
        patch: ProjectPatch,
        dry_run: bool,
        actor: Actor,
    ) -> Result<ProjectManifest, String> {
        let manifest = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let mut manifest = load_manifest(&root)?;

            if let Some(name) = patch.name {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Err("project name must not be empty".into());
                }
                manifest.name = trimmed.to_string();
            }
            if let Some(group) = patch.group {
                let trimmed = group.trim();
                if trimmed.is_empty() {
                    return Err("project group must not be empty".into());
                }
                manifest.group = trimmed.to_string();
            }
            if let Some(mode_label) = patch.mode_label {
                manifest.mode_label = mode_label.trim().to_string();
            }
            if let Some(isolation) = patch.isolation {
                manifest.isolation = isolation;
            }
            if let Some(tracker) = patch.tracker {
                manifest.tracker = tracker;
            }
            if let Some(scopes) = patch.scopes {
                let mut dedup = HashSet::new();
                manifest.scopes = scopes
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && dedup.insert(s.clone()))
                    .collect();
            }
            if let Some(repos) = patch.repos {
                manifest.repos = validate_repo_specs(repos)?;
            }
            if let Some(max_attempts) = patch.max_attempts {
                if !(1..=10).contains(&max_attempts) {
                    return Err(format!(
                        "max_attempts must be between 1 and 10 (got {max_attempts})"
                    ));
                }
                if actor == Actor::Agent && max_attempts > manifest.max_attempts {
                    return Err(format!(
                        "agents cannot raise max_attempts above {} (got {max_attempts})",
                        manifest.max_attempts
                    ));
                }
                manifest.max_attempts = max_attempts;
            }
            if let Some(state_repo) = patch.state_repo {
                if actor == Actor::Agent {
                    return Err(
                        "agents cannot modify state_repo; changing state sync repo requires human approval"
                            .into(),
                    );
                }
                manifest.state_repo = match state_repo {
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(machine::validate_state_repo_url(trimmed)?)
                        }
                    }
                    None => None,
                };
            }
            if let Some(enabled) = patch.sync_enabled {
                if actor == Actor::Agent {
                    return Err(
                        "agents cannot modify sync_enabled; changing state sync opt-in requires human approval"
                            .into(),
                    );
                }
                manifest.sync_enabled = enabled;
            }
            if let Some(term_opt) = patch.coordinator_terminal {
                if actor == Actor::Agent {
                    return Err(
                        "agents cannot modify coordinator_terminal; attaching a coordinator requires human approval"
                            .into(),
                    );
                }
                manifest.coordinator_terminal = match term_opt {
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(validate_terminal_addr(trimmed)?)
                        }
                    }
                    None => None,
                };
            }
            if let Some(tool_opt) = patch.coordinator_tool {
                if actor == Actor::Agent {
                    return Err(
                        "agents cannot modify coordinator_tool; changing coordinator tool requires human approval"
                            .into(),
                    );
                }
                manifest.coordinator_tool = match tool_opt {
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            let (_, family, _) = parse_agent_tool(trimmed)?;
                            Some(family.to_string())
                        }
                    }
                    None => None,
                };
            }
            if let Some(enabled) = patch.autopilot {
                if actor == Actor::Agent && enabled {
                    return Err(
                        "agents cannot enable autopilot; toggling autopilot ON requires human approval"
                            .into(),
                    );
                }
                manifest.autopilot = enabled;
                if patch.orchestration_mode.is_none() {
                    manifest.orchestration_mode = Some(if !enabled {
                        OrchestrationMode::Observer
                    } else if manifest.orchestration_mode == Some(OrchestrationMode::Coordinator)
                        || manifest
                            .coordinator_terminal
                            .as_deref()
                            .map(str::trim)
                            .is_some_and(|s| !s.is_empty())
                    {
                        OrchestrationMode::Coordinator
                    } else {
                        OrchestrationMode::Autopilot
                    });
                }
            }
            if let Some(mode) = patch.orchestration_mode {
                if actor == Actor::Agent {
                    return Err(
                        "agents cannot change orchestration_mode; switching orchestration mode requires human approval"
                            .into(),
                    );
                }
                manifest.orchestration_mode = Some(mode);
                manifest.autopilot = mode != OrchestrationMode::Observer;
            }
            if let Some(tool) = patch.autopilot_tool {
                let (_, family, _) = parse_agent_tool(&tool)?;
                manifest.autopilot_tool = family.to_string();
            }
            if let Some(tool) = patch.autopilot_review_tool {
                let (_, family, _) = parse_agent_tool(&tool)?;
                manifest.autopilot_review_tool = family.to_string();
            }
            if let Some(mins) = patch.autopilot_timeout_mins {
                if !(5..=240).contains(&mins) {
                    return Err(format!(
                        "autopilot_timeout_mins must be between 5 and 240 (got {mins})"
                    ));
                }
                manifest.autopilot_timeout_mins = mins;
            }
            if let Some(machine_opt) = patch.autopilot_machine {
                if actor == Actor::Agent {
                    return Err(
                        "agents cannot modify autopilot_machine; changing autopilot target machine requires human approval"
                            .into(),
                    );
                }
                manifest.autopilot_machine = match machine_opt {
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(machine::validate_machine_name(trimmed)?)
                        }
                    }
                    None => None,
                };
            }
            if let Some(workers_opt) = patch.autopilot_workers {
                if actor == Actor::Agent {
                    return Err(
                        "agents cannot modify autopilot_workers; changing autopilot worker cap requires human approval"
                            .into(),
                    );
                }
                manifest.autopilot_workers = match workers_opt {
                    Some(n) => {
                        if !(1..=12).contains(&n) {
                            return Err(format!(
                                "autopilot_workers must be between 1 and 12 (got {n})"
                            ));
                        }
                        Some(n)
                    }
                    None => None,
                };
            }
            if let Some(parallel) = patch.allow_parallel_scopes {
                if actor == Actor::Agent {
                    return Err(
                        "agents cannot modify allow_parallel_scopes; changing trunk scope concurrency requires human approval"
                            .into(),
                    );
                }
                manifest.allow_parallel_scopes = parallel;
            }
            if let Some(skip_perms) = patch.autopilot_skip_permissions {
                if actor == Actor::Agent {
                    return Err(
                        "agents cannot modify autopilot_skip_permissions; skipping agent permissions requires human approval"
                            .into(),
                    );
                }
                manifest.autopilot_skip_permissions = skip_perms;
            }
            if let Some(gh_repo) = patch.gh_repo {
                if actor == Actor::Agent {
                    return Err(
                        "agents cannot modify gh_repo; changing GitHub sync repo requires human approval"
                            .into(),
                    );
                }
                manifest.gh_repo = match gh_repo {
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(validate_gh_repo(trimmed)?)
                        }
                    }
                    None => None,
                };
            }
            if let Some(gh_label) = patch.gh_label {
                manifest.gh_label = match gh_label {
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(validate_gh_label(trimmed)?)
                        }
                    }
                    None => None,
                };
            }
            if let Some(id_prefix) = patch.id_prefix {
                manifest.id_prefix = match id_prefix {
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(validate_id_prefix(trimmed)?)
                        }
                    }
                    None => None,
                };
            }

            if dry_run {
                return Ok(manifest);
            }
            write_typed_json(&root.join(".flightdeck/project.json"), &manifest)?;
            manifest
        };
        self.refresh_and_bump();
        Ok(manifest)
    }

    /// Sets the workspace's orchestration mode (`observer`, `coordinator`, or `autopilot`) and
    /// optionally updates `coordinator_terminal`, keeping `manifest.autopilot` synchronized.
    /// Human-only: agents cannot switch orchestration mode or attach a coordinator.
    pub fn set_orchestration_mode(
        &self,
        ws_id: &str,
        mode: OrchestrationMode,
        coordinator_terminal: Option<Option<String>>,
        actor: Actor,
    ) -> Result<ProjectManifest, String> {
        self.patch_project(
            ws_id,
            ProjectPatch {
                orchestration_mode: Some(mode),
                coordinator_terminal,
                ..Default::default()
            },
            false,
            actor,
        )
    }

    /// Toggles background orchestration cleanly while preserving `Coordinator` mode if already
    /// configured or attached to a coordinator terminal.
    pub fn set_autopilot(
        &self,
        ws_id: &str,
        enabled: bool,
        actor: Actor,
    ) -> Result<ProjectManifest, String> {
        self.patch_project(
            ws_id,
            ProjectPatch {
                autopilot: Some(enabled),
                ..Default::default()
            },
            false,
            actor,
        )
    }

    /// Records a worker question on `card_id` and queues a `worker_ask` event in `.flightdeck/coord-inbox.json`.
    pub fn ask_coordinator(
        &self,
        ws_id: &str,
        card_id: &str,
        question: &str,
        from_terminal: Option<&str>,
    ) -> Result<PendingAsk, String> {
        let question = question.trim();
        if question.is_empty() {
            return Err("question must not be empty".into());
        }
        let validated_term = match from_terminal.map(str::trim).filter(|s| !s.is_empty()) {
            Some(term) => Some(validate_terminal_addr(term)?),
            None => None,
        };

        let ask = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let (mut card, path) = load_card_with_path(&root, card_id)?;

            let next_num = card
                .asks
                .iter()
                .filter_map(|a| {
                    a.id.strip_prefix("ask-")
                        .and_then(|n| n.parse::<u64>().ok())
                })
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            let ask_id = format!("ask-{next_num}");
            let now = paths::now_ms();
            let ask = PendingAsk {
                id: ask_id.clone(),
                from_terminal: validated_term.clone(),
                question: question.to_string(),
                created_at_ms: now,
                answered_at_ms: None,
                answer: None,
                escalated_to_po: false,
            };
            card.asks.push(ask.clone());
            let term_suffix = validated_term
                .as_deref()
                .map(|t| format!(" from {t}"))
                .unwrap_or_default();
            card.steps.push(CardStep {
                name: "Question".into(),
                status: "waiting".into(),
                summary: question.to_string(),
                dur: String::new(),
                log: format!("Ask {ask_id}{term_suffix}"),
            });
            card.last_activity_ms = Some(now);
            card.updated_at_ms = Some(now);
            write_typed_json(&path, &card)?;
            append_coord_event(
                &root,
                "worker_ask",
                &card.id,
                question.to_string(),
                validated_term,
                Some(ask_id),
                now,
            )?;
            ask
        };
        self.refresh_and_bump();
        Ok(ask)
    }

    /// Marks `ask_id` on `card_id` answered, optionally escalating a PO `DecisionGate` onto the card,
    /// and returns `(updated_card, target_terminal)` so the caller can deliver the reply into the worker terminal.
    pub fn reply_worker(
        &self,
        ws_id: &str,
        card_id: &str,
        ask_id: &str,
        answer: &str,
        escalate_po: bool,
    ) -> Result<(Card, Option<String>), String> {
        let ask_id = ask_id.trim();
        if ask_id.is_empty() {
            return Err("ask_id must not be empty".into());
        }
        let trimmed_answer = answer.trim();
        if trimmed_answer.is_empty() && !escalate_po {
            return Err("answer must not be empty".into());
        }
        let answer_text = if trimmed_answer.is_empty() {
            "Escalated to PO for decision".to_string()
        } else {
            trimmed_answer.to_string()
        };

        let result = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let (mut card, path) = load_card_with_path(&root, card_id)?;
            let now = paths::now_ms();

            let (ask_from_term, ask_question) = {
                let ask = card
                    .asks
                    .iter_mut()
                    .find(|a| a.id == ask_id)
                    .ok_or_else(|| format!("ask {ask_id:?} not found on card {card_id:?}"))?;
                ask.answer = Some(answer_text.clone());
                ask.answered_at_ms = Some(now);
                ask.escalated_to_po = escalate_po;
                (ask.from_terminal.clone(), ask.question.clone())
            };

            card.steps.push(CardStep {
                name: "Reply".into(),
                status: if escalate_po {
                    "escalated".into()
                } else {
                    "ok".into()
                },
                summary: answer_text.clone(),
                dur: String::new(),
                log: format!(
                    "Reply to {ask_id}{}",
                    if escalate_po {
                        " (escalated to PO)"
                    } else {
                        ""
                    }
                ),
            });

            if escalate_po {
                let dec_id = format!("dec-{ask_id}");
                if !card.decisions.iter().any(|d| d.id == dec_id) {
                    card.decisions.push(DecisionGate {
                        id: dec_id,
                        title: ask_question,
                        options: vec![
                            DecisionOption {
                                title: "Approve proposal".into(),
                                desc: answer_text.clone(),
                            },
                            DecisionOption {
                                title: "Reject / revise".into(),
                                desc: String::new(),
                            },
                        ],
                        picked: None,
                    });
                }
            }

            let target_terminal = ask_from_term
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| find_card_worker_terminal(&card));

            card.last_activity_ms = Some(now);
            card.updated_at_ms = Some(now);
            write_typed_json(&path, &card)?;
            (card, target_terminal)
        };
        self.refresh_and_bump();
        Ok(result)
    }

    /// Sends round-2 feedback back into an existing worker session while tracking `attempt_epoch`
    /// and enforcing the Circuit Breaker for non-human actors.
    pub fn followup_worker(
        &self,
        ws_id: &str,
        card_id: &str,
        feedback: &str,
        actor: Actor,
    ) -> Result<(Card, Option<String>), String> {
        let feedback = feedback.trim();
        if feedback.is_empty() {
            return Err("feedback must not be empty".into());
        }

        let result = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let manifest = load_manifest(&root)?;
            let (mut card, path) = load_card_with_path(&root, card_id)?;

            if let Some(reason) = card
                .hold_reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Err(format!(
                    "card {card_id:?} is on hold ({reason}); resume it before sending follow-up"
                ));
            }

            let now = paths::now_ms();
            card.attempt_epoch = card.attempt_epoch.saturating_add(1);
            card.updated_at_ms = Some(now);
            let max_attempts = manifest.max_attempts.max(1);

            if actor != Actor::Human && card.attempt_epoch > max_attempts {
                let hold_msg = format!(
                    "Loop limit reached ({} attempts) — needs human review",
                    card.attempt_epoch
                );
                card.hold_reason = Some(hold_msg.clone());
                card.steps.push(CardStep {
                    name: "Circuit breaker".into(),
                    status: "hold".into(),
                    summary: hold_msg,
                    dur: String::new(),
                    log: format!(
                        "Auto-held on follow-up at attempt_epoch {} (limit {max_attempts})",
                        card.attempt_epoch
                    ),
                });
                write_typed_json(&path, &card)?;
                (card, None)
            } else {
                let existing_terminal = find_card_worker_terminal(&card);
                if let Some(ref term) = existing_terminal
                    && let Some(track) = card.tracks.iter_mut().rev().find(|t| {
                        t.terminal
                            .as_deref()
                            .map(str::trim)
                            .is_some_and(|s| s == term)
                    })
                {
                    track.status = "active".into();
                }
                card.stale_evidence = false;
                card.last_activity_ms = Some(now);
                let term_suffix = existing_terminal
                    .as_deref()
                    .map(|t| format!(" -> {t}"))
                    .unwrap_or_default();
                card.steps.push(CardStep {
                    name: "Follow-up".into(),
                    status: "running".into(),
                    summary: feedback.to_string(),
                    dur: String::new(),
                    log: format!("Attempt #{}{term_suffix}: {feedback}", card.attempt_epoch),
                });
                write_typed_json(&path, &card)?;
                (card, existing_terminal)
            }
        };
        self.refresh_and_bump();
        Ok(result)
    }

    /// Returns host-local coordinator events persisted in `.flightdeck/coord-inbox.json`.
    pub fn list_coord_inbox(&self, ws_id: &str) -> Result<Vec<CoordEvent>, String> {
        let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let root = self.resolve_workspace_root(ws_id)?;
        Ok(load_coord_inbox(&root))
    }

    /// Marks the given event IDs in `.flightdeck/coord-inbox.json` as delivered.
    pub fn mark_coord_events_delivered(&self, ws_id: &str, ids: &[String]) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        let id_set: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let changed = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let mut events = load_coord_inbox(&root);
            let now = paths::now_ms();
            let mut mutated = false;
            for ev in &mut events {
                if ev.delivered_at_ms.is_none() && id_set.contains(ev.id.as_str()) {
                    ev.delivered_at_ms = Some(now);
                    mutated = true;
                }
            }
            if mutated {
                write_typed_json(&coord_inbox_path(&root), &events)?;
            }
            mutated
        };
        if changed {
            self.refresh_and_bump();
        }
        Ok(())
    }

    /// Returns a compact, token-efficient snapshot strictly scoped to `ws_id` with zero other
    /// workspaces visible and zero machine auth-profile secrets exposed.
    pub fn workspace_context_json(&self, ws_id: &str) -> Result<Value, String> {
        let (root, manifest, board, cards, overlaps) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let manifest = load_manifest(&root)?;
            let board = load_board(&root)?;
            let cards = load_cards(&root);
            let overlaps = st.overlaps.get(ws_id).cloned().unwrap_or_default();
            (root, manifest, board, cards, overlaps)
        };

        let machine_cfg = machine::load_machine_from(&self.machine_path);
        let col_map: HashMap<&str, &ColumnDef> =
            board.columns.iter().map(|c| (c.id.as_str(), c)).collect();

        let mut queue_n = 0usize;
        let mut active_n = 0usize;
        let mut gate_n = 0usize;
        let mut done_n = 0usize;
        let mut needs_human_n = 0usize;
        let mut pending_asks_n = 0usize;

        let card_summaries: Vec<Value> = cards
            .iter()
            .map(|card| {
                let col_def = col_map.get(card.col.as_str()).copied();
                match col_def.map(|c| c.kind) {
                    Some(ColumnKind::Queue) => queue_n += 1,
                    Some(ColumnKind::Active) => active_n += 1,
                    Some(ColumnKind::Gate) => gate_n += 1,
                    Some(ColumnKind::Done) => done_n += 1,
                    None => {}
                }
                let is_done = col_def.is_some_and(|c| c.kind == ColumnKind::Done);
                let is_gate = col_def.is_some_and(|c| c.kind == ColumnKind::Gate);
                let active_hold = card
                    .hold_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let pending_decisions =
                    card.decisions.iter().filter(|d| d.picked.is_none()).count();
                let card_pending_asks = card
                    .asks
                    .iter()
                    .filter(|a| a.answered_at_ms.is_none())
                    .count();
                pending_asks_n += card_pending_asks;
                if !is_done
                    && (is_gate
                        || active_hold.is_some()
                        || card.stale_evidence
                        || pending_decisions > 0)
                {
                    needs_human_n += 1;
                }
                let checks_ok = card.evidence.iter().filter(|e| e.ok).count();
                let tracks: Vec<Value> = card
                    .tracks
                    .iter()
                    .map(|t| {
                        json!({
                            "label": t.label,
                            "repo": t.repo,
                            "branch": t.branch,
                            "status": t.status,
                            "pr": t.pr,
                            "terminal": t.terminal,
                        })
                    })
                    .collect();
                json!({
                    "id": card.id,
                    "title": card.title,
                    "col": card.col,
                    "scopes": card.scopes,
                    "needs": card.needs,
                    "owner_machine": card.owner_machine,
                    "attempt_epoch": card.attempt_epoch,
                    "last_writer_model": card.last_writer_model,
                    "head_sha": card.head_sha,
                    "stale_evidence": card.stale_evidence,
                    "hold_reason": active_hold,
                    "pending_decisions": pending_decisions,
                    "pending_asks": card_pending_asks,
                    "asks": card.asks,
                    "checks_ok": checks_ok,
                    "checks_total": card.evidence.len(),
                    "tracks": tracks,
                    "brief_first": card.brief.first().cloned().unwrap_or_default(),
                    "steps_count": card.steps.len(),
                    "external_ref": card.external_ref,
                    "summary_changed": card.summary_changed,
                    "summary_verified": card.summary_verified,
                    "summary_risk": card.summary_risk,
                    "started_at_ms": card.started_at_ms,
                    "last_activity_ms": card.last_activity_ms,
                    "priority": card.priority,
                })
            })
            .collect();

        let columns_json: Vec<Value> = board
            .columns
            .iter()
            .map(|c| {
                let mut val = serde_json::to_value(c).unwrap_or_else(|_| json!({}));
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("external_state".into(), json!(c.kind.external_state()));
                }
                val
            })
            .collect();

        let project_key = effective_project_key(&root, &manifest);
        let orch_mode = effective_orchestration_mode(&manifest);
        let coord_tool = effective_coordinator_tool(&manifest);
        let coord_inbox = load_coord_inbox(&root);

        Ok(json!({
            "manifest": {
                "id": manifest.id,
                "name": manifest.name,
                "group": manifest.group,
                "project_key": project_key,
                "isolation": manifest.isolation,
                "tracker": manifest.tracker,
                "mode_label": manifest.mode_label,
                "scopes": manifest.scopes,
                "repos": manifest.repos,
                "max_attempts": manifest.max_attempts,
                "state_repo": manifest.state_repo.as_deref().map(machine::redact_repo_url),
                "sync_enabled": manifest.sync_enabled,
                "autopilot": manifest.autopilot,
                "orchestration_mode": orch_mode,
                "coordinator_terminal": manifest.coordinator_terminal,
                "coordinator_tool": coord_tool,
                "autopilot_tool": manifest.autopilot_tool,
                "autopilot_review_tool": manifest.autopilot_review_tool,
                "autopilot_timeout_mins": manifest.autopilot_timeout_mins,
                "autopilot_machine": manifest.autopilot_machine,
                "autopilot_workers": manifest.autopilot_workers,
                "allow_parallel_scopes": manifest.allow_parallel_scopes,
                "autopilot_skip_permissions": manifest.autopilot_skip_permissions,
                "gh_repo": manifest.gh_repo,
                "gh_label": manifest.gh_label,
                "id_prefix": manifest.id_prefix,
                "is_demo": is_under_demo_root(&root),
            },
            "project_key": project_key,
            "orchestration_mode": orch_mode,
            "coordinator_terminal": manifest.coordinator_terminal,
            "coordinator_tool": coord_tool,
            "pending_asks": pending_asks_n,
            "coord_inbox": coord_inbox,
            "columns": columns_json,
            "cards": card_summaries,
            "overlaps": overlaps,
            "counts": {
                "total": cards.len(),
                "queue": queue_n,
                "active": active_n,
                "gate": gate_n,
                "done": done_n,
                "needs_human": needs_human_n,
                "pending_asks": pending_asks_n,
            },
            "machine": machine::summary_json(&machine_cfg),
        }))
    }

    /// Exports a full, secret-free single-workspace snapshot for remote bridging (preserving
    /// complete card `body`, `brief`, `steps`, `evidence`, `decisions`, `tracks`, PO summaries,
    /// screenshot metadata, repo branch info, and `project_key`).
    pub fn export_workspace_json(&self, ws_id: &str) -> Result<Value, String> {
        let (root, manifest, board, cards, overlaps) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let manifest = load_manifest(&root)?;
            let board = load_board(&root)?;
            let cards = load_cards(&root);
            let overlaps = st.overlaps.get(ws_id).cloned().unwrap_or_default();
            (root, manifest, board, cards, overlaps)
        };

        let machine_cfg = machine::load_machine_from(&self.machine_path);
        let project_key = effective_project_key(&root, &manifest);
        let col_map: HashMap<&str, &ColumnDef> =
            board.columns.iter().map(|c| (c.id.as_str(), c)).collect();

        let mut queue_n = 0usize;
        let mut active_n = 0usize;
        let mut gate_n = 0usize;
        let mut done_n = 0usize;
        let mut needs_human_n = 0usize;
        let mut pending_asks_n = 0usize;

        let full_cards: Vec<Value> = cards
            .iter()
            .map(|card| {
                let col_def = col_map.get(card.col.as_str()).copied();
                match col_def.map(|c| c.kind) {
                    Some(ColumnKind::Queue) => queue_n += 1,
                    Some(ColumnKind::Active) => active_n += 1,
                    Some(ColumnKind::Gate) => gate_n += 1,
                    Some(ColumnKind::Done) => done_n += 1,
                    None => {}
                }
                let is_done = col_def.is_some_and(|c| c.kind == ColumnKind::Done);
                let is_gate = col_def.is_some_and(|c| c.kind == ColumnKind::Gate);
                let active_hold = card
                    .hold_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let pending_decisions =
                    card.decisions.iter().filter(|d| d.picked.is_none()).count();
                let card_pending_asks = card
                    .asks
                    .iter()
                    .filter(|a| a.answered_at_ms.is_none())
                    .count();
                pending_asks_n += card_pending_asks;
                if !is_done
                    && (is_gate
                        || active_hold.is_some()
                        || card.stale_evidence
                        || pending_decisions > 0)
                {
                    needs_human_n += 1;
                }
                let checks_ok = card.evidence.iter().filter(|e| e.ok).count();
                let mut val = serde_json::to_value(card).unwrap_or_else(|_| json!({}));
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("body".into(), json!(card.brief.join("\n")));
                    obj.insert(
                        "brief_first".into(),
                        json!(card.brief.first().cloned().unwrap_or_default()),
                    );
                    obj.insert("asks".into(), json!(card.asks));
                    obj.insert("pending_asks".into(), json!(card_pending_asks));
                    obj.insert("pending_decisions".into(), json!(pending_decisions));
                    obj.insert("checks_ok".into(), json!(checks_ok));
                    obj.insert("checks_total".into(), json!(card.evidence.len()));
                    obj.insert("steps_count".into(), json!(card.steps.len()));
                }
                val
            })
            .collect();

        let columns_json: Vec<Value> = board
            .columns
            .iter()
            .map(|c| {
                let mut val = serde_json::to_value(c).unwrap_or_else(|_| json!({}));
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("external_state".into(), json!(c.kind.external_state()));
                }
                val
            })
            .collect();

        let repos_json: Vec<Value> = manifest
            .repos
            .iter()
            .map(|r| {
                let repo_dir = resolve_manifest_repo_dir(&root, Some(r));
                let (current_branch, head_sha) = board_ops::read_current_branch_and_head(&repo_dir);
                let mut val = serde_json::to_value(r).unwrap_or_else(|_| json!({}));
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("current_branch".into(), json!(current_branch));
                    obj.insert("head_sha".into(), json!(head_sha));
                }
                val
            })
            .collect();

        let orch_mode = effective_orchestration_mode(&manifest);
        let coord_tool = effective_coordinator_tool(&manifest);
        let coord_inbox = load_coord_inbox(&root);

        Ok(json!({
            "manifest": {
                "id": manifest.id,
                "name": manifest.name,
                "group": manifest.group,
                "project_key": project_key,
                "isolation": manifest.isolation,
                "tracker": manifest.tracker,
                "mode_label": manifest.mode_label,
                "scopes": manifest.scopes,
                "repos": manifest.repos,
                "max_attempts": manifest.max_attempts,
                "state_repo": manifest.state_repo.as_deref().map(machine::redact_repo_url),
                "sync_enabled": manifest.sync_enabled,
                "autopilot": manifest.autopilot,
                "orchestration_mode": orch_mode,
                "coordinator_terminal": manifest.coordinator_terminal,
                "coordinator_tool": coord_tool,
                "autopilot_tool": manifest.autopilot_tool,
                "autopilot_review_tool": manifest.autopilot_review_tool,
                "autopilot_timeout_mins": manifest.autopilot_timeout_mins,
                "autopilot_machine": manifest.autopilot_machine,
                "autopilot_workers": manifest.autopilot_workers,
                "allow_parallel_scopes": manifest.allow_parallel_scopes,
                "autopilot_skip_permissions": manifest.autopilot_skip_permissions,
                "gh_repo": manifest.gh_repo,
                "gh_label": manifest.gh_label,
                "id_prefix": manifest.id_prefix,
                "is_demo": is_under_demo_root(&root),
            },
            "project_key": project_key,
            "orchestration_mode": orch_mode,
            "coordinator_terminal": manifest.coordinator_terminal,
            "coordinator_tool": coord_tool,
            "pending_asks": pending_asks_n,
            "coord_inbox": coord_inbox,
            "columns": columns_json,
            "cards": full_cards,
            "overlaps": overlaps,
            "repos": repos_json,
            "counts": {
                "total": cards.len(),
                "queue": queue_n,
                "active": active_n,
                "gate": gate_n,
                "done": done_n,
                "needs_human": needs_human_n,
                "pending_asks": pending_asks_n,
            },
            "machine": machine::summary_json(&machine_cfg),
        }))
    }

    /// Resolves `(local_ws_id, local_root)` for `ws_id`, matching either a direct local workspace
    /// registration or a local checkout sharing the same canonical `project_key` as a bridged remote ID.
    pub fn local_checkout_for_ws(&self, ws_id: &str) -> Option<(String, PathBuf)> {
        let reg = machine::load_registry_from(&self.registry_path);
        let remote_map = self.remote_snapshots_clone();
        find_local_checkout_in(&reg.workspaces, &remote_map, ws_id)
    }

    /// Prepares a card and execution plan to launch an AI coding agent (`claude`, `codex`, `agy`).
    /// Enforces `diff_last_writer`, resolves/creates worktree when applicable, advances a `Queue`
    /// card only to the immediate next column when it is `Active`, and records `"Agent started"`.
    pub fn prepare_run_agent(
        &self,
        ws_id: &str,
        card_id: &str,
        tool: &str,
        machine: Option<&str>,
    ) -> Result<(Card, RunPlan), String> {
        let (argv, tool_family, tool_display) = parse_agent_tool(tool)?;
        let (card, plan) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let reg = machine::load_registry_from(&self.registry_path);
            let root = match self.resolve_workspace_root(ws_id) {
                Ok(r) => r,
                Err(orig_err) => {
                    if let Some((_, local_root)) =
                        find_local_checkout_in(&reg.workspaces, &st.remote_snapshots, ws_id)
                        && load_card_with_path(&local_root, card_id).is_ok()
                    {
                        local_root
                    } else {
                        return Err(orig_err);
                    }
                }
            };
            let manifest = load_manifest(&root)?;
            let board = load_board(&root)?;
            let (mut card, path) = load_card_with_path(&root, card_id)?;

            let cur_idx = board
                .columns
                .iter()
                .position(|c| c.id == card.col)
                .ok_or_else(|| format!("card {card_id:?} is in unknown column {:?}", card.col))?;
            let cur_col = &board.columns[cur_idx];
            let target_col_idx = if cur_col.kind == ColumnKind::Queue
                && let Some(next) = board.columns.get(cur_idx + 1)
                && next.kind == ColumnKind::Active
            {
                cur_idx + 1
            } else {
                cur_idx
            };
            let effective_col = &board.columns[target_col_idx];

            if effective_col.diff_last_writer
                && let Some(prev) = card.last_writer_model.as_deref()
            {
                let prev_family = normalize_model_family(prev);
                if prev_family != "other" && prev_family == tool_family {
                    return Err(format!(
                        "column {:?} requires a different model than last writer ({prev}); pick another agent tool",
                        effective_col.name
                    ));
                }
            }

            let machine_cfg = machine::load_machine_from(&self.machine_path);
            let target_machine = machine
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| machine_cfg.machine_id.clone());
            let is_local =
                target_machine == machine_cfg.machine_id || target_machine == machine_cfg.hc_name;

            let peer_checkout_root = if !is_local {
                let pk = effective_project_key(&root, &manifest);
                pk.and_then(|key| {
                    reg.workspaces.iter().find_map(|entry| {
                        let peer_m = entry.machine.as_deref()?;
                        if peer_m != target_machine {
                            return None;
                        }
                        let snap = st.remote_snapshots.get(&entry.id);
                        let peer_pk = remote_board::extract_remote_project_key(entry, snap)?;
                        peer_pk
                            .eq_ignore_ascii_case(&key)
                            .then(|| entry.root.clone())
                    })
                })
            } else {
                None
            };

            let existing_track = card
                .tracks
                .iter()
                .find(|t| !t.worktree.trim().is_empty())
                .or_else(|| card.tracks.first());

            let (folder, branch, worktree) = if !is_local {
                let b = existing_track
                    .map(|t| t.branch.trim().to_string())
                    .filter(|s| !s.is_empty());
                let target_folder =
                    peer_checkout_root.unwrap_or_else(|| root.to_string_lossy().into_owned());
                (target_folder, b, None)
            } else if manifest.isolation == IsolationMode::SharedTrunk {
                let b = existing_track
                    .map(|t| t.branch.trim().to_string())
                    .filter(|s| !s.is_empty());
                (root.to_string_lossy().into_owned(), b, None)
            } else if let Some(track) = existing_track
                && !track.worktree.trim().is_empty()
            {
                let expanded = paths::expand_tilde(track.worktree.trim());
                let p = PathBuf::from(&expanded);
                let resolved = if p.is_absolute() { p } else { root.join(p) };
                let b = (!track.branch.trim().is_empty()).then(|| track.branch.trim().to_string());
                if resolved.is_dir() || Path::new(&expanded).is_absolute() {
                    let s = resolved.to_string_lossy().into_owned();
                    (s.clone(), b, Some(s))
                } else {
                    (root.to_string_lossy().into_owned(), b, None)
                }
            } else {
                ensure_flightdeck_gitignore(&root.join(".flightdeck"))?;
                let wt_path = root
                    .join(".flightdeck/worktrees")
                    .join(safe_card_filename(&card.id));
                let branch_name = format!("fd/{}", paths::safe_slug(&card.id));
                match board_ops::prepare_worktree(&root, &wt_path, &branch_name) {
                    Ok(created) => {
                        let s = created.to_string_lossy().into_owned();
                        (s.clone(), Some(branch_name), Some(s))
                    }
                    Err(_) => (root.to_string_lossy().into_owned(), None, None),
                }
            };

            let tab_name = format!("{}-{tool_family}", paths::safe_slug(&card.id));
            let prompt = build_agent_prompt(&manifest, effective_col, &card);

            let now = paths::now_ms();
            if card.started_at_ms.is_none() {
                card.started_at_ms = Some(now);
            }
            card.last_activity_ms = Some(now);
            card.updated_at_ms = Some(now);
            card.owner_machine = Some(target_machine.clone());
            card.last_writer_model = Some(tool_display.to_string());
            if cur_col.kind == ColumnKind::Queue && target_col_idx != cur_idx {
                card.col = effective_col.id.clone();
            }

            let track_idx = card
                .tracks
                .iter()
                .position(|t| !matches!(t.status.as_str(), "merged" | "done"))
                .or_else(|| (!card.tracks.is_empty()).then_some(0));
            if let Some(idx) = track_idx {
                let track = &mut card.tracks[idx];
                track.status = "active".into();
                if track.branch.trim().is_empty()
                    && let Some(ref b) = branch
                {
                    track.branch = b.clone();
                }
                if track.worktree.trim().is_empty()
                    && let Some(ref wt) = worktree
                {
                    track.worktree = wt.clone();
                }
            } else {
                let default_repo = manifest
                    .repos
                    .first()
                    .map(|r| r.name.clone())
                    .unwrap_or_else(|| manifest.id.clone());
                let default_merge =
                    manifest
                        .repos
                        .first()
                        .map(|r| r.merge)
                        .unwrap_or(match manifest.isolation {
                            IsolationMode::SharedTrunk => MergeStrategy::Trunk,
                            IsolationMode::WorktreePr => MergeStrategy::Squash,
                        });
                card.tracks.push(ExecTrack {
                    label: default_repo.clone(),
                    status: "active".into(),
                    repo: default_repo,
                    branch: branch.clone().unwrap_or_default(),
                    worktree: worktree.clone().unwrap_or_default(),
                    merge: Some(default_merge),
                    pr: None,
                    after: Vec::new(),
                    terminal: None,
                });
            }

            card.steps.push(CardStep {
                name: "Agent started".into(),
                status: "running".into(),
                summary: format!("{tool_display} on {target_machine}"),
                dur: String::new(),
                log: format!(
                    "Tool: {tool_display} | Folder: {folder}{}",
                    branch
                        .as_deref()
                        .map(|b| format!(" | Branch: {b}"))
                        .unwrap_or_default()
                ),
            });

            write_typed_json(&path, &card)?;
            let plan = RunPlan {
                folder,
                tab_name,
                argv,
                prompt,
                machine: target_machine,
                branch,
                worktree,
                skip_permissions: false,
            };
            (card, plan)
        };
        self.refresh_and_bump();
        Ok((card, plan))
    }

    /// Links a Herdr terminal identifier onto a matching (or first/new) `ExecTrack` on `card_id`.
    pub fn link_terminal(
        &self,
        ws_id: &str,
        card_id: &str,
        terminal: &str,
        track_label: Option<&str>,
    ) -> Result<Card, String> {
        let terminal = terminal.trim();
        if terminal.is_empty() {
            return Err("terminal address must not be empty".into());
        }
        let card = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let manifest = load_manifest(&root)?;
            let (mut card, path) = load_card_with_path(&root, card_id)?;

            if let Some(lbl) = track_label.map(str::trim).filter(|s| !s.is_empty()) {
                let track_idx = card
                    .tracks
                    .iter()
                    .position(|t| t.label == lbl || t.repo == lbl)
                    .or_else(|| {
                        card.tracks.iter().position(|t| {
                            t.label.eq_ignore_ascii_case(lbl) || t.repo.eq_ignore_ascii_case(lbl)
                        })
                    });
                if let Some(idx) = track_idx {
                    card.tracks[idx].status = "active".into();
                    card.tracks[idx].terminal = Some(terminal.to_string());
                } else {
                    card.tracks.push(ExecTrack {
                        label: lbl.to_string(),
                        status: "active".into(),
                        repo: lbl.to_string(),
                        branch: String::new(),
                        worktree: String::new(),
                        merge: None,
                        pr: None,
                        after: Vec::new(),
                        terminal: Some(terminal.to_string()),
                    });
                }
            } else {
                let track_idx = card
                    .tracks
                    .iter()
                    .position(|t| !matches!(t.status.as_str(), "merged" | "done"))
                    .or_else(|| (!card.tracks.is_empty()).then_some(0));
                if let Some(idx) = track_idx {
                    card.tracks[idx].status = "active".into();
                    card.tracks[idx].terminal = Some(terminal.to_string());
                } else {
                    let default_repo = manifest
                        .repos
                        .first()
                        .map(|r| r.name.clone())
                        .unwrap_or_else(|| manifest.id.clone());
                    card.tracks.push(ExecTrack {
                        label: default_repo.clone(),
                        status: "active".into(),
                        repo: default_repo,
                        branch: String::new(),
                        worktree: String::new(),
                        merge: None,
                        pr: None,
                        after: Vec::new(),
                        terminal: Some(terminal.to_string()),
                    });
                }
            }

            card.updated_at_ms = Some(paths::now_ms());
            write_typed_json(&path, &card)?;
            card
        };
        self.refresh_and_bump();
        Ok(card)
    }

    /// Persists host-local `MachineConfig` atomically and broadcasts a view update.
    pub fn save_machine(&self, cfg: MachineConfig) -> Result<MachineConfig, String> {
        if cfg.machine_id.trim().is_empty() {
            return Err("machine_id must not be empty".into());
        }
        {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            machine::save_machine_to(&self.machine_path, &cfg)?;
        }
        self.refresh_and_bump();
        Ok(cfg)
    }

    /// Runs `detect_file_overlaps` across active (non-Done) cards in `ws_id` and caches results.
    pub fn scan_overlaps(&self, ws_id: &str) -> Result<Vec<Overlap>, String> {
        let (root, manifest, active_cards) = {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let root = self.resolve_workspace_root(ws_id)?;
            let manifest = load_manifest(&root)?;
            let board = load_board(&root)?;
            let done_cols: HashSet<String> = board
                .columns
                .iter()
                .filter(|c| c.kind == ColumnKind::Done)
                .map(|c| c.id.clone())
                .collect();
            let active_cards: Vec<Card> = load_cards(&root)
                .into_iter()
                .filter(|c| !done_cols.contains(&c.col))
                .collect();
            (root, manifest, active_cards)
        };

        let overlaps = board_ops::detect_file_overlaps(&root, &manifest.repos, &active_cards);
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.overlaps.insert(ws_id.to_string(), overlaps.clone());
        }
        self.version.fetch_add(1, Ordering::SeqCst);
        (self.on_change)();
        Ok(overlaps)
    }

    /// Builds the full JSON payload pushed under `{"view": "board", "value": ...}`.
    pub fn view_json(&self) -> Value {
        let machine_cfg = machine::load_machine_from(&self.machine_path);
        let heavy_locked = machine::is_heavy_locked(&machine_cfg);
        let mut machine_val = serde_json::to_value(&machine_cfg).unwrap_or_else(|_| json!({}));
        if let Some(obj) = machine_val.as_object_mut() {
            obj.insert("heavy_locked".into(), json!(heavy_locked));
            if let Some(raw_repo) = machine_cfg.state_repo.as_deref() {
                obj.insert(
                    "state_repo".into(),
                    json!(machine::redact_repo_url(raw_repo)),
                );
            }
        }

        let local_machine_name = if machine_cfg.hc_name.trim().is_empty() {
            machine_cfg.machine_id.clone()
        } else {
            machine_cfg.hc_name.clone()
        };

        let reg = machine::load_registry_from(&self.registry_path);
        let (overlaps_map, remote_map, sync_states_map) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.overlaps.clone(),
                st.remote_snapshots.clone(),
                st.sync_states.clone(),
            )
        };

        struct WorkspaceCandidate {
            is_local: bool,
            project_key: Option<String>,
            checkout: CheckoutInfo,
            effective_state_repo: Option<String>,
            sync_state: SyncStateInfo,
            card_count: usize,
            latest_activity_ms: u64,
            online: bool,
            ws_val: Value,
            gates: Vec<Value>,
            needs: Vec<Value>,
        }

        let mut candidates: Vec<WorkspaceCandidate> = Vec::new();

        for entry in reg.workspaces {
            if let Some(ref remote_machine_name) = entry.machine {
                let snap = remote_map.get(&entry.id);
                let (ws_val, r_gates, r_needs) =
                    remote_board::workspace_view_from_snapshot(&entry, snap);
                let project_key = remote_board::extract_remote_project_key(&entry, snap);
                let offline = ws_val["remote_offline"].as_bool().unwrap_or(true);
                let cards_arr = ws_val["cards"].as_array();
                let card_count = cards_arr.map_or(0, Vec::len);
                let latest_activity_ms = cards_arr
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|c| {
                                c["updated_at_ms"]
                                    .as_u64()
                                    .or_else(|| c["last_activity_ms"].as_u64())
                                    .or_else(|| c["started_at_ms"].as_u64())
                            })
                            .max()
                            .unwrap_or(0)
                    })
                    .unwrap_or(0);
                let remote_repo = ws_val["state_repo"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let remote_ws_id = entry
                    .remote_ws_id
                    .clone()
                    .unwrap_or_else(|| entry.id.clone());
                let checkout = CheckoutInfo {
                    machine: remote_machine_name.clone(),
                    root: entry.root.clone(),
                    local: false,
                    ws_id: remote_ws_id,
                    online: !offline,
                };
                let sync_state = SyncStateInfo {
                    repo: remote_repo.clone(),
                    last_sync_ms: None,
                    status: "idle".into(),
                    error: None,
                };
                candidates.push(WorkspaceCandidate {
                    is_local: false,
                    project_key,
                    checkout,
                    effective_state_repo: remote_repo,
                    sync_state,
                    card_count,
                    latest_activity_ms,
                    online: !offline,
                    ws_val,
                    gates: r_gates,
                    needs: r_needs,
                });
                continue;
            }

            let root = PathBuf::from(&entry.root);
            let Ok(manifest) = load_manifest(&root) else {
                continue;
            };
            let Ok(board) = load_board(&root) else {
                continue;
            };
            let cards_with_paths = load_cards_with_paths(&root);
            let cards: Vec<Card> = cards_with_paths.iter().map(|(c, _)| c.clone()).collect();
            let col_map: HashMap<&str, &ColumnDef> =
                board.columns.iter().map(|c| (c.id.as_str(), c)).collect();

            let mut local_gates = Vec::new();
            let mut local_needs = Vec::new();
            let mut latest_activity_ms = 0u64;

            for (card, card_path) in &cards_with_paths {
                let file_mtime_ms = std::fs::metadata(card_path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let card_ts = card
                    .updated_at_ms
                    .or(card.last_activity_ms)
                    .or(card.started_at_ms)
                    .unwrap_or(file_mtime_ms);
                latest_activity_ms = latest_activity_ms.max(card_ts);

                let col_def = col_map.get(card.col.as_str()).copied();
                let is_gate = col_def.is_some_and(|c| c.kind == ColumnKind::Gate);
                let is_done = col_def.is_some_and(|c| c.kind == ColumnKind::Done);
                let pending_decisions =
                    card.decisions.iter().filter(|d| d.picked.is_none()).count();
                let active_hold = card
                    .hold_reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let approve_label = col_def
                    .and_then(|c| c.approve_label.as_deref())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Approve");
                let col_name = col_def.map(|c| c.name.as_str()).unwrap_or(&card.col);

                if let Some(gate_col) = col_def.filter(|_| is_gate) {
                    local_gates.push(json!({
                        "workspace_id": manifest.id,
                        "workspace_name": manifest.name,
                        "group": manifest.group,
                        "card_id": card.id,
                        "title": card.title,
                        "col_id": gate_col.id,
                        "col_name": gate_col.name,
                        "approve_label": approve_label,
                        "stale_evidence": card.stale_evidence,
                        "hold_reason": card.hold_reason,
                        "pending_decisions": pending_decisions,
                        "brief_first": card.brief.first().cloned().unwrap_or_default(),
                    }));
                }

                if !is_done
                    && (is_gate
                        || active_hold.is_some()
                        || card.stale_evidence
                        || pending_decisions > 0)
                {
                    let needs_kind = if pending_decisions > 0 {
                        "decide"
                    } else if active_hold.is_some() || card.stale_evidence {
                        "fix"
                    } else {
                        "approve"
                    };
                    let checks_ok = card.evidence.iter().filter(|e| e.ok).count();
                    local_needs.push(json!({
                        "workspace_id": manifest.id,
                        "workspace_name": manifest.name,
                        "workspace_group": manifest.group,
                        "card_id": card.id,
                        "title": card.title,
                        "col": card.col,
                        "col_name": col_name,
                        "approve_label": approve_label,
                        "stale_evidence": card.stale_evidence,
                        "hold_reason": active_hold,
                        "pending_decisions": pending_decisions,
                        "needs_kind": needs_kind,
                        "checks_ok": checks_ok,
                        "checks_total": card.evidence.len(),
                        "owner_machine": card.owner_machine,
                        "attempt_epoch": card.attempt_epoch,
                    }));
                }
            }

            let mode_label = if manifest.mode_label.trim().is_empty() {
                match manifest.isolation {
                    IsolationMode::WorktreePr => "worktree-pr".to_string(),
                    IsolationMode::SharedTrunk => "shared-trunk".to_string(),
                }
            } else {
                manifest.mode_label.clone()
            };
            let overlaps = overlaps_map.get(&manifest.id).cloned().unwrap_or_default();
            let columns_json: Vec<Value> = board
                .columns
                .iter()
                .map(|c| {
                    let mut val = serde_json::to_value(c).unwrap_or_else(|_| json!({}));
                    if let Some(obj) = val.as_object_mut() {
                        obj.insert("external_state".into(), json!(c.kind.external_state()));
                    }
                    val
                })
                .collect();
            let cards_json: Vec<Value> = cards
                .iter()
                .map(|card| card_to_view_json(&root, card))
                .collect();

            let project_key = effective_project_key(&root, &manifest).or_else(|| {
                entry
                    .project_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| normalize_git_remote_key(s).unwrap_or_else(|| s.to_ascii_lowercase()))
            });
            let effective_repo =
                state_sync::effective_state_repo_for(&root, &manifest, &machine_cfg);
            let redacted_effective = effective_repo.as_deref().map(machine::redact_repo_url);
            let sync_state = sync_states_map
                .get(&manifest.id)
                .filter(|cached| cached.repo == redacted_effective)
                .cloned()
                .unwrap_or_else(|| SyncStateInfo {
                    repo: redacted_effective.clone(),
                    last_sync_ms: None,
                    status: "idle".into(),
                    error: None,
                });
            let checkout = CheckoutInfo {
                machine: local_machine_name.clone(),
                root: entry.root.clone(),
                local: true,
                ws_id: manifest.id.clone(),
                online: true,
            };

            let orch_mode = effective_orchestration_mode(&manifest);
            let coord_tool = effective_coordinator_tool(&manifest);
            let pending_asks: usize = cards
                .iter()
                .map(|c| c.asks.iter().filter(|a| a.answered_at_ms.is_none()).count())
                .sum();
            let coord_inbox = load_coord_inbox(&root);

            let ws_val = json!({
                "id": manifest.id,
                "name": manifest.name,
                "group": manifest.group,
                "project_key": project_key,
                "root": entry.root,
                "profile": manifest.profile,
                "isolation": manifest.isolation,
                "tracker": manifest.tracker,
                "mode_label": mode_label,
                "scopes": manifest.scopes,
                "repos": manifest.repos,
                "max_attempts": manifest.max_attempts,
                "state_repo": manifest.state_repo.as_deref().map(machine::redact_repo_url),
                "sync_enabled": manifest.sync_enabled,
                "autopilot": manifest.autopilot,
                "orchestration_mode": orch_mode,
                "coordinator_terminal": manifest.coordinator_terminal,
                "coordinator_tool": coord_tool,
                "pending_asks": pending_asks,
                "coord_inbox": coord_inbox,
                "autopilot_tool": manifest.autopilot_tool,
                "autopilot_review_tool": manifest.autopilot_review_tool,
                "autopilot_timeout_mins": manifest.autopilot_timeout_mins,
                "autopilot_machine": manifest.autopilot_machine,
                "autopilot_workers": manifest.autopilot_workers,
                "allow_parallel_scopes": manifest.allow_parallel_scopes,
                "autopilot_skip_permissions": manifest.autopilot_skip_permissions,
                "gh_repo": manifest.gh_repo,
                "gh_label": manifest.gh_label,
                "id_prefix": manifest.id_prefix,
                "remote_machine": Value::Null,
                "remote_offline": false,
                "is_demo": is_under_demo_root(&root),
                "overlaps": overlaps,
                "columns": columns_json,
                "cards": cards_json,
            });

            candidates.push(WorkspaceCandidate {
                is_local: true,
                project_key,
                checkout,
                effective_state_repo: effective_repo,
                sync_state,
                card_count: cards.len(),
                latest_activity_ms,
                online: true,
                ws_val,
                gates: local_gates,
                needs: local_needs,
            });
        }

        let mut key_groups: HashMap<String, Vec<usize>> = HashMap::new();
        let mut emission_order: Vec<Result<String, usize>> = Vec::new();
        for (idx, cand) in candidates.iter().enumerate() {
            if let Some(ref pk) = cand.project_key {
                let norm = pk.to_ascii_lowercase();
                let entry = key_groups.entry(norm.clone()).or_default();
                if entry.is_empty() {
                    emission_order.push(Ok(norm));
                }
                entry.push(idx);
            } else {
                emission_order.push(Err(idx));
            }
        }

        let mut all_gates = Vec::new();
        let mut all_needs = Vec::new();
        let mut workspaces = Vec::new();

        for item in emission_order {
            let group_indices: Vec<usize> = match item {
                Ok(key) => key_groups.remove(&key).unwrap_or_default(),
                Err(idx) => vec![idx],
            };
            if group_indices.is_empty() {
                continue;
            }

            let mut checkouts: Vec<CheckoutInfo> = Vec::with_capacity(group_indices.len());
            for &i in &group_indices {
                if candidates[i].is_local {
                    checkouts.push(candidates[i].checkout.clone());
                }
            }
            for &i in &group_indices {
                if !candidates[i].is_local {
                    checkouts.push(candidates[i].checkout.clone());
                }
            }

            let local_idx = group_indices
                .iter()
                .copied()
                .find(|&i| candidates[i].is_local);
            let best_remote_idx = group_indices
                .iter()
                .copied()
                .filter(|&i| !candidates[i].is_local)
                .max_by_key(|&i| {
                    (
                        candidates[i].online,
                        candidates[i].card_count,
                        candidates[i].latest_activity_ms,
                    )
                });

            let (chosen_idx, sync_mode) = match (local_idx, best_remote_idx) {
                (Some(li), Some(ri)) => {
                    if candidates[li].effective_state_repo.is_some() {
                        (li, "hybrid")
                    } else {
                        let local = &candidates[li];
                        let remote = &candidates[ri];
                        let remote_wins = (local.card_count == 0 && remote.card_count > 0)
                            || (remote.online
                                && remote.card_count > 0
                                && remote.latest_activity_ms > local.latest_activity_ms);
                        if remote_wins {
                            (ri, "remote-bridge")
                        } else {
                            (li, "local")
                        }
                    }
                }
                (Some(li), None) => {
                    let mode = if candidates[li].effective_state_repo.is_some() {
                        "hybrid"
                    } else {
                        "local"
                    };
                    (li, mode)
                }
                (None, Some(ri)) => (ri, "remote-bridge"),
                (None, None) => continue,
            };

            let chosen = &candidates[chosen_idx];
            let mut ws_val = chosen.ws_val.clone();
            if let Some(obj) = ws_val.as_object_mut() {
                obj.insert("project_key".into(), json!(chosen.project_key));
                obj.insert(
                    "checkouts".into(),
                    serde_json::to_value(&checkouts).unwrap_or_else(|_| json!([])),
                );
                obj.insert("sync_mode".into(), json!(sync_mode));
                obj.insert(
                    "sync_state".into(),
                    serde_json::to_value(&chosen.sync_state).unwrap_or(Value::Null),
                );
            }
            all_gates.extend(chosen.gates.iter().cloned());
            all_needs.extend(chosen.needs.iter().cloned());
            workspaces.push(ws_val);
        }

        json!({
            "version": self.version(),
            "machine": machine_val,
            "all_gates": all_gates,
            "all_needs": all_needs,
            "workspaces": workspaces,
        })
    }

    pub(crate) fn resolve_workspace_root(&self, ws_id: &str) -> Result<PathBuf, String> {
        let reg = machine::load_registry_from(&self.registry_path);
        let entry = reg
            .workspaces
            .into_iter()
            .find(|w| w.id == ws_id)
            .ok_or_else(|| format!("workspace {ws_id:?} not found"))?;
        if let Some(machine) = entry.machine {
            return Err(format!(
                "workspace {ws_id:?} is on remote machine {machine:?}"
            ));
        }
        Ok(PathBuf::from(entry.root))
    }
}

fn find_local_checkout_in(
    entries: &[WorkspaceEntry],
    remote_map: &HashMap<String, RemoteSnapshot>,
    ws_id: &str,
) -> Option<(String, PathBuf)> {
    if let Some(local) = entries
        .iter()
        .find(|w| w.machine.is_none() && w.id == ws_id)
    {
        return Some((local.id.clone(), PathBuf::from(&local.root)));
    }
    let target = entries
        .iter()
        .find(|w| w.id == ws_id || w.remote_ws_id.as_deref() == Some(ws_id))?;
    let target_key = if target.machine.is_some() {
        remote_board::extract_remote_project_key(target, remote_map.get(&target.id))
    } else {
        let root = PathBuf::from(&target.root);
        load_manifest(&root)
            .ok()
            .and_then(|m| effective_project_key(&root, &m))
            .or_else(|| target.project_key.clone())
    }?;
    for entry in entries.iter().filter(|w| w.machine.is_none()) {
        let root = PathBuf::from(&entry.root);
        let key = load_manifest(&root)
            .ok()
            .and_then(|m| effective_project_key(&root, &m))
            .or_else(|| entry.project_key.clone());
        if key
            .as_deref()
            .is_some_and(|k| k.eq_ignore_ascii_case(&target_key))
        {
            return Some((entry.id.clone(), root));
        }
    }
    None
}

fn load_manifest(root: &Path) -> Result<ProjectManifest, String> {
    let path = root.join(".flightdeck/project.json");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("invalid {}: {e}", path.display()))
}

fn load_board(root: &Path) -> Result<BoardConfig, String> {
    let path = root.join(".flightdeck/board.json");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("invalid {}: {e}", path.display()))
}

fn load_cards(root: &Path) -> Vec<Card> {
    load_cards_with_paths(root)
        .into_iter()
        .map(|(c, _)| c)
        .collect()
}

fn load_cards_with_paths(root: &Path) -> Vec<(Card, PathBuf)> {
    let dir = root.join(".flightdeck/tasks");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut cards = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(card) = serde_json::from_str::<Card>(&text)
        {
            cards.push((card, path));
        }
    }
    cards.sort_by_key(|(a, _)| natural_card_key(&a.id));
    cards
}

fn load_card_with_path(root: &Path, card_id: &str) -> Result<(Card, PathBuf), String> {
    let direct = root
        .join(".flightdeck/tasks")
        .join(format!("{}.json", safe_card_filename(card_id)));
    if let Ok(text) = std::fs::read_to_string(&direct)
        && let Ok(card) = serde_json::from_str::<Card>(&text)
        && card.id == card_id
    {
        return Ok((card, direct));
    }
    load_cards_with_paths(root)
        .into_iter()
        .find(|(c, _)| c.id == card_id)
        .ok_or_else(|| format!("card {card_id:?} not found"))
}

fn write_card(root: &Path, card: &Card) -> Result<(), String> {
    let path = load_card_with_path(root, &card.id)
        .map(|(_, existing_path)| existing_path)
        .unwrap_or_else(|_| {
            root.join(".flightdeck/tasks")
                .join(format!("{}.json", safe_card_filename(&card.id)))
        });
    if path.exists() {
        let existing_id = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Card>(&t).ok())
            .map(|c| c.id);
        if existing_id.as_deref() != Some(card.id.as_str()) {
            return Err(format!(
                "task file {} already belongs to another card ({:?})",
                path.display(),
                existing_id
            ));
        }
    }
    write_typed_json(&path, card)
}

fn write_typed_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    paths::write_atomic(path, &bytes).map_err(|e| e.to_string())
}

fn validate_card_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id != id.trim()
        || id.starts_with('.')
        || id.ends_with('.')
        || id.starts_with('-')
        || id.ends_with('-')
        || id.contains("..")
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        || !id.chars().any(|c| c.is_ascii_alphanumeric())
    {
        return Err(format!("invalid card id {id:?}"));
    }
    Ok(())
}

fn safe_card_filename(id: &str) -> String {
    let cleaned: String = id
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() {
        "card".into()
    } else {
        trimmed.to_string()
    }
}

fn expand_path(dir: &Path) -> PathBuf {
    dir.to_str()
        .map(|s| PathBuf::from(paths::expand_tilde(s)))
        .unwrap_or_else(|| dir.to_path_buf())
}

fn non_empty_opt(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn apply_bounce_to_card(
    manifest: &ProjectManifest,
    board: &BoardConfig,
    card: &mut Card,
    note: Option<&str>,
) -> Result<(), String> {
    let cur_col = board.columns.iter().find(|c| c.id == card.col);
    let target_col = cur_col
        .and_then(|c| c.bounce_to.as_deref())
        .filter(|id| board.columns.iter().any(|c| c.id == *id))
        .map(str::to_string)
        .or_else(|| {
            board
                .columns
                .iter()
                .find(|c| c.kind == ColumnKind::Active)
                .map(|c| c.id.clone())
        })
        .or_else(|| board.columns.first().map(|c| c.id.clone()))
        .ok_or_else(|| format!("workspace {:?} has no columns", manifest.id))?;

    let reason = note
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Changes requested");

    card.attempt_epoch = card.attempt_epoch.saturating_add(1);
    card.stale_evidence = true;
    for track in &mut card.tracks {
        if track.status == "active" {
            track.status = "bounced".into();
        }
    }
    card.brief
        .push(format!("Bounce (epoch {}): {reason}", card.attempt_epoch));
    let from_name = cur_col.map(|c| c.name.as_str()).unwrap_or(&card.col);
    card.steps.push(CardStep {
        name: format!("Bounce #{}", card.attempt_epoch),
        status: "rejected".into(),
        summary: reason.to_string(),
        dur: String::new(),
        log: format!("Bounced from {from_name} -> {target_col}: {reason}"),
    });

    let max_attempts = manifest.max_attempts.max(1);
    if card.attempt_epoch >= max_attempts {
        let hold_msg = format!(
            "Loop limit reached ({} attempts) — needs human review",
            card.attempt_epoch
        );
        card.hold_reason = Some(hold_msg.clone());
        card.steps.push(CardStep {
            name: "Circuit breaker".into(),
            status: "hold".into(),
            summary: hold_msg,
            dur: String::new(),
            log: format!(
                "Auto-held at attempt_epoch {} (limit {max_attempts})",
                card.attempt_epoch
            ),
        });
    }

    card.col = target_col;
    Ok(())
}

fn resolve_manifest_repo_dir(root: &Path, spec: Option<&RepoSpec>) -> PathBuf {
    match spec {
        Some(s) => {
            let trimmed = s.path.trim();
            if trimmed.is_empty() || trimmed == "." {
                root.to_path_buf()
            } else {
                let p = PathBuf::from(paths::expand_tilde(trimmed));
                if p.is_absolute() { p } else { root.join(p) }
            }
        }
        None => root.to_path_buf(),
    }
}

fn parse_gh_external_ref(
    ext_ref: Option<&str>,
    fallback_repo: Option<&str>,
) -> Result<(String, u64), String> {
    let raw = ext_ref
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "gate hook gh-close-issue requires card.external_ref (e.g. \"gh:owner/repo#123\")"
                .to_string()
        })?;
    let body = raw.strip_prefix("gh:").unwrap_or(raw);
    if let Some((repo_part, num_part)) = body.rsplit_once('#') {
        let num = num_part
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| format!("invalid GitHub issue number in external_ref {raw:?}"))?;
        let repo = if repo_part.trim().is_empty() {
            let fb = fallback_repo
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    format!("external_ref {raw:?} omits repo and manifest.gh_repo is unset")
                })?;
            validate_gh_repo(fb)?
        } else {
            validate_gh_repo(repo_part.trim())?
        };
        return Ok((repo, num));
    }
    Err(format!(
        "invalid GitHub external_ref {raw:?} (expected \"gh:owner/repo#number\")"
    ))
}

fn is_safe_pr_ref(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.starts_with('-')
        && !raw
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
}

fn execute_gate_hook(
    root: &Path,
    manifest: &ProjectManifest,
    machine_cfg: &MachineConfig,
    card: &Card,
    hook: GateHook,
) -> Result<(GateHookResult, Option<String>), String> {
    let profile = manifest
        .profile
        .as_deref()
        .and_then(|name| machine_cfg.profiles.get(name));

    match hook {
        GateHook::None => Ok((
            GateHookResult {
                hook,
                ok: true,
                summary: "No gate hook configured".into(),
                detail: String::new(),
            },
            None,
        )),
        GateHook::GhCloseIssue => {
            let (repo, number) =
                parse_gh_external_ref(card.external_ref.as_deref(), manifest.gh_repo.as_deref())?;
            let comment = match card
                .summary_changed
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(changed) => format!("Approved via Flightdeck ({}): {changed}", card.id),
                None => format!("Approved and closed via Flightdeck ({}).", card.id),
            };
            let detail = gh_sync::close_gh_issue(&repo, number, &comment, profile)
                .map_err(|e| format!("gate hook gh-close-issue failed: {e}"))?;
            Ok((
                GateHookResult {
                    hook,
                    ok: true,
                    summary: format!("Closed {repo}#{number}"),
                    detail,
                },
                None,
            ))
        }
        GateHook::GhMergeSquash | GateHook::GhMerge => {
            let track = card
                .tracks
                .iter()
                .find(|t| {
                    !matches!(t.status.as_str(), "merged" | "done")
                        && (t.pr.as_deref().is_some_and(|p| !p.trim().is_empty())
                            || !t.branch.trim().is_empty())
                })
                .ok_or_else(|| {
                    "gate hook gh-merge requires an active track with a PR ref or branch"
                        .to_string()
                })?;
            let raw_pr = track
                .pr
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| track.branch.trim());
            let pr_ref = match raw_pr.strip_prefix('#') {
                Some(digits)
                    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) =>
                {
                    digits
                }
                _ => raw_pr,
            };
            if !is_safe_pr_ref(pr_ref) {
                return Err(format!("invalid PR reference {raw_pr:?}"));
            }
            let merge_flag = if hook == GateHook::GhMergeSquash {
                "--squash"
            } else {
                "--merge"
            };
            let mut cmd = Command::new("gh");
            cmd.args(["pr", "merge", pr_ref, merge_flag]);
            if let Some(repo) = manifest
                .gh_repo
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let valid = validate_gh_repo(repo)?;
                cmd.args(["-R", &valid]);
            } else {
                let spec = manifest
                    .repos
                    .iter()
                    .find(|r| r.name == track.repo)
                    .or_else(|| manifest.repos.first());
                cmd.current_dir(resolve_manifest_repo_dir(root, spec));
            }
            if let Some(p) = profile {
                board_ops::apply_auth_profile(&mut cmd, p);
            }
            let out = cmd
                .output()
                .map_err(|e| format!("gate hook gh pr merge spawn failed: {e}"))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let detail = if stderr.is_empty() { stdout } else { stderr };
                return Err(format!("gate hook gh pr merge failed: {detail}"));
            }
            let detail = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok((
                GateHookResult {
                    hook,
                    ok: true,
                    summary: format!("Merged PR {raw_pr}"),
                    detail,
                },
                None,
            ))
        }
        GateHook::CommitTrunk => {
            let repo_dir = resolve_manifest_repo_dir(root, manifest.repos.first());
            let mut leased = Vec::new();
            for raw in &card.scopes {
                let trimmed = raw.trim();
                if trimmed.is_empty()
                    || trimmed == "."
                    || trimmed.starts_with('/')
                    || trimmed.starts_with(':')
                    || trimmed.contains("..")
                    || trimmed
                        .chars()
                        .any(|c| matches!(c, '*' | '?' | '[' | '\0') || c.is_control())
                {
                    continue;
                }
                let path_exists = repo_dir.join(trimmed).exists();
                let git_dirty = if !path_exists {
                    Command::new("git")
                        .arg("-C")
                        .arg(&repo_dir)
                        .args(["status", "--porcelain", "--", trimmed])
                        .output()
                        .ok()
                        .is_some_and(|o| o.status.success() && !o.stdout.is_empty())
                } else {
                    false
                };
                if path_exists || git_dirty {
                    leased.push(trimmed.to_string());
                }
            }
            if leased.is_empty() {
                return Err(
                    "gate hook commit-trunk found no valid leased paths in card.scopes".into(),
                );
            }
            let msg = format!("{}: {}", card.id, card.title);
            let sha = board_ops::commit_scoped_trunk(&repo_dir, &leased, &msg)
                .map_err(|e| format!("gate hook commit-trunk failed: {e}"))?;
            let short = &sha[..sha.len().min(7)];
            Ok((
                GateHookResult {
                    hook,
                    ok: true,
                    summary: format!("Committed trunk ({short})"),
                    detail: sha.clone(),
                },
                Some(sha),
            ))
        }
    }
}

pub(crate) fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn has_valid_image_magic(ext: &str, head: &[u8]) -> bool {
    match ext {
        "png" => head.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        "jpg" | "jpeg" => head.starts_with(&[0xFF, 0xD8, 0xFF]),
        "webp" => head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP",
        _ => false,
    }
}

/// Safely stages a workspace screenshot image under `<herdr-app-home>/mods/flightdeck/_shots/`
/// when that mod directory exists, rejecting path traversal, root-escaping symlinks, non-image
/// canonical targets or magic bytes, and files exceeding 10 MB.
pub fn stage_screenshot_asset(ws_root: &Path, raw_path: &str) -> Option<String> {
    const MAX_SHOT_BYTES: u64 = 10 * 1024 * 1024;

    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c == '\0') {
        return None;
    }
    let raw_p = Path::new(trimmed);
    for comp in raw_p.components() {
        if matches!(comp, Component::ParentDir) {
            return None;
        }
    }

    let ext = raw_p
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") {
        return None;
    }

    let candidate = if raw_p.is_absolute() {
        raw_p.to_path_buf()
    } else {
        ws_root.join(raw_p)
    };
    let canon_file = std::fs::canonicalize(&candidate).ok()?;
    let canon_ext = canon_file
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())?;
    if !matches!(canon_ext.as_str(), "png" | "jpg" | "jpeg" | "webp") {
        return None;
    }
    let meta = std::fs::metadata(&canon_file).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_SHOT_BYTES {
        return None;
    }

    let in_ws = std::fs::canonicalize(ws_root)
        .ok()
        .is_some_and(|root| canon_file.starts_with(&root));
    let in_cache = std::fs::canonicalize(paths::cache_dir())
        .ok()
        .is_some_and(|cache| canon_file.starts_with(&cache));
    if !in_ws && !in_cache {
        return None;
    }

    let mut header = [0u8; 12];
    let mut file = std::fs::File::open(&canon_file).ok()?;
    let n = file.read(&mut header).ok()?;
    if !has_valid_image_magic(&canon_ext, &header[..n]) {
        return None;
    }

    let mod_dir = paths::herdr_app_home().join("mods/flightdeck");
    if !mod_dir.is_dir() {
        return None;
    }
    let shots_dir = mod_dir.join("_shots");
    std::fs::create_dir_all(&shots_dir).ok()?;

    let hash = fnv1a_64(canon_file.to_string_lossy().as_bytes());
    let filename = format!("{hash:016x}.{canon_ext}");
    let dest = shots_dir.join(&filename);

    let needs_copy = match std::fs::metadata(&dest) {
        Ok(dest_meta) => {
            let src_mtime = meta.modified().ok();
            let dst_mtime = dest_meta.modified().ok();
            dest_meta.len() != meta.len() || src_mtime > dst_mtime
        }
        Err(_) => true,
    };
    if needs_copy {
        let bytes = std::fs::read(&canon_file).ok()?;
        paths::write_atomic(&dest, &bytes).ok()?;
    }

    Some(format!("mods/flightdeck/_shots/{filename}"))
}

fn card_to_view_json(ws_root: &Path, card: &Card) -> Value {
    let mut val = serde_json::to_value(card).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut() {
        obj.insert("asks".into(), json!(card.asks));
        let pending_asks = card
            .asks
            .iter()
            .filter(|a| a.answered_at_ms.is_none())
            .count();
        obj.insert("pending_asks".into(), json!(pending_asks));
    }
    if let Some(arr) = val.get_mut("screenshots").and_then(Value::as_array_mut) {
        for (shot_val, shot) in arr.iter_mut().zip(card.screenshots.iter()) {
            if let Some(asset) = stage_screenshot_asset(ws_root, &shot.path)
                && let Some(obj) = shot_val.as_object_mut()
            {
                obj.insert("asset".into(), json!(asset));
            }
        }
    }
    val
}

pub(crate) fn has_active_hold(card: &Card) -> bool {
    card.hold_reason
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
}

fn find_card_worker_terminal(card: &Card) -> Option<String> {
    card.tracks
        .iter()
        .rev()
        .find(|t| matches!(t.status.as_str(), "active" | "reported"))
        .and_then(|t| t.terminal.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            card.tracks.iter().rev().find_map(|t| {
                t.terminal
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
        })
        .map(str::to_string)
}

const COORD_INBOX_MAX_EVENTS: usize = 60;

fn coord_inbox_path(root: &Path) -> PathBuf {
    root.join(".flightdeck/coord-inbox.json")
}

pub(crate) fn load_coord_inbox(root: &Path) -> Vec<CoordEvent> {
    std::fs::read_to_string(coord_inbox_path(root))
        .ok()
        .and_then(|text| serde_json::from_str::<Vec<CoordEvent>>(&text).ok())
        .unwrap_or_default()
}

pub(crate) fn append_coord_event(
    root: &Path,
    kind: &str,
    card_id: &str,
    summary: String,
    from_terminal: Option<String>,
    ask_id: Option<String>,
    now_ms: u64,
) -> Result<CoordEvent, String> {
    let path = coord_inbox_path(root);
    let mut events = load_coord_inbox(root);
    let next_num = events
        .iter()
        .filter_map(|e| e.id.strip_prefix("ev-").and_then(|n| n.parse::<u64>().ok()))
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let event = CoordEvent {
        id: format!("ev-{next_num}"),
        kind: kind.to_string(),
        card_id: card_id.to_string(),
        summary,
        from_terminal,
        ask_id,
        created_at_ms: now_ms,
        delivered_at_ms: None,
    };
    events.push(event.clone());
    while events.len() > COORD_INBOX_MAX_EVENTS {
        if let Some(pos) = events.iter().position(|e| e.delivered_at_ms.is_some()) {
            events.remove(pos);
        } else {
            events.remove(0);
        }
    }
    write_typed_json(&path, &events)?;
    Ok(event)
}

pub(crate) fn prefix_for_manifest(manifest: &ProjectManifest) -> String {
    if let Some(custom) = manifest
        .id_prefix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return custom.to_string();
    }
    let seg = manifest
        .id
        .trim()
        .split(['-', '_', ' '])
        .find(|s| !s.is_empty())
        .unwrap_or("");
    let cleaned: String = seg
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect::<String>()
        .to_ascii_uppercase();
    if cleaned
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
    {
        cleaned
    } else {
        "T".into()
    }
}

/// Allocates the next monotonic sequential card ID using `manifest.id_prefix` (or workspace ID
/// prefix fallback), scanning both `existing_cards` and `.flightdeck/tasks/*.json`.
pub fn next_card_id(root: &Path, manifest: &ProjectManifest, existing_cards: &[Card]) -> String {
    let prefix = prefix_for_manifest(manifest);
    let prefix_dash = format!("{prefix}-");
    let prefix_dash_lower = prefix_dash.to_ascii_lowercase();
    let tasks_dir = root.join(".flightdeck/tasks");

    let parse_num = |raw: &str| -> Option<u64> {
        let lower = raw.to_ascii_lowercase();
        let rest = lower.strip_prefix(&prefix_dash_lower)?;
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            rest.parse::<u64>().ok()
        } else {
            None
        }
    };

    let mut max_n = existing_cards
        .iter()
        .filter_map(|c| parse_num(&c.id))
        .max()
        .unwrap_or(0);

    if let Ok(entries) = std::fs::read_dir(&tasks_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && let Some(n) = parse_num(stem)
            {
                max_n = max_n.max(n);
            }
        }
    }

    let mut n = max_n.saturating_add(1);
    loop {
        let candidate = format!("{prefix}-{n}");
        let file = tasks_dir.join(format!("{}.json", safe_card_filename(&candidate)));
        let clash = existing_cards
            .iter()
            .any(|c| c.id.eq_ignore_ascii_case(&candidate))
            || file.exists();
        if !clash {
            return candidate;
        }
        n = n.saturating_add(1);
    }
}

pub(crate) fn validate_gh_repo(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() != 2 {
        return Err(format!("invalid gh_repo {raw:?} (expected \"owner/repo\")"));
    }
    for part in &parts {
        if part.is_empty()
            || part.starts_with('-')
            || *part == "."
            || *part == ".."
            || part.contains("..")
            || !part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err(format!(
                "invalid gh_repo {raw:?} (owner/repo must match [A-Za-z0-9._-]+/[A-Za-z0-9._-]+ without leading -)"
            ));
        }
    }
    Ok(trimmed.to_string())
}

pub(crate) fn validate_gh_label(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.len() > 100
        || trimmed.chars().any(|c| c.is_control() || c == '\0')
    {
        return Err(format!("invalid gh_label {raw:?}"));
    }
    Ok(trimmed.to_string())
}

fn validate_id_prefix(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let mut chars = trimmed.chars();
    let ok = (1..=8).contains(&trimmed.len())
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric());
    if !ok {
        return Err(format!(
            "invalid id_prefix {raw:?} (must match [A-Za-z][A-Za-z0-9]{{0,7}})"
        ));
    }
    Ok(trimmed.to_string())
}

fn natural_card_key(id: &str) -> (String, u64, String) {
    if let Some((prefix, num_str)) = id.rsplit_once('-')
        && let Ok(n) = num_str.parse::<u64>()
    {
        return (prefix.to_lowercase(), n, id.to_string());
    }
    (id.to_lowercase(), u64::MAX, id.to_string())
}

fn stat_entry(path: &Path) -> Option<(String, u64, u128)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((path.to_string_lossy().into_owned(), meta.len(), mtime))
}

fn compute_fingerprint(registry_path: &Path, machine_path: &Path) -> Vec<(String, u64, u128)> {
    let mut fp = Vec::new();
    for p in [registry_path, machine_path] {
        if let Some(item) = stat_entry(p) {
            fp.push(item);
        }
    }
    let machine_cfg = machine::load_machine_from(machine_path);
    fp.push((
        format!("heavy_lock:{}", machine_cfg.heavy_lock),
        u64::from(machine::is_heavy_locked(&machine_cfg)),
        0,
    ));
    let reg = machine::load_registry_from(registry_path);
    for ws in reg.workspaces {
        if ws.machine.is_some() {
            continue;
        }
        let fd_dir = PathBuf::from(&ws.root).join(".flightdeck");
        for name in ["project.json", "board.json"] {
            if let Some(item) = stat_entry(&fd_dir.join(name)) {
                fp.push(item);
            }
        }
        if let Ok(entries) = std::fs::read_dir(fd_dir.join("tasks")) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("json")
                    && let Some(item) = stat_entry(&p)
                {
                    fp.push(item);
                }
            }
        }
    }
    fp.sort();
    fp
}

fn is_skipped_scan_dir(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "node_modules" | "target")
}

fn dir_has_ios_marker(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if (name.eq_ignore_ascii_case("ios") && path.is_dir())
            || name.ends_with(".xcodeproj")
            || name.ends_with(".xcworkspace")
        {
            return true;
        }
    }
    false
}

fn is_company_path(path_str: &str) -> bool {
    let norm = path_str.replace('\\', "/").to_ascii_lowercase();
    norm.contains("/digiex/")
        || norm.ends_with("/digiex")
        || norm.contains("/work/")
        || norm.ends_with("/work")
}

fn is_company_remote(info: &board_ops::GitRepoInfo) -> bool {
    if info.forge == ForgeKind::Gitlab {
        return true;
    }
    if let Some(host) = info.remote_host.as_deref() {
        let is_public_github = host == "github.com" || host.ends_with(".github.com");
        if !is_public_github
            && (!host.contains("github")
                || host.contains("work")
                || host.contains("corp")
                || host.contains("company")
                || host.contains("digiex"))
        {
            return true;
        }
    }
    if let Some(org) = info.remote_org.as_deref()
        && (org == "digiex"
            || org.ends_with("-corp")
            || org.ends_with("-company")
            || org.ends_with("-enterprise"))
    {
        return true;
    }
    false
}

fn aggregate_forge(repos: &[DetectedRepo]) -> ForgeKind {
    if repos.is_empty() {
        return ForgeKind::Local;
    }
    let mut github = 0usize;
    let mut gitlab = 0usize;
    for r in repos {
        match r.forge {
            ForgeKind::Github => github += 1,
            ForgeKind::Gitlab => gitlab += 1,
            ForgeKind::Local => {}
        }
    }
    if gitlab > 0 && gitlab >= github {
        ForgeKind::Gitlab
    } else if github > 0 {
        ForgeKind::Github
    } else {
        ForgeKind::Local
    }
}

fn aggregate_default_branch(repos: &[DetectedRepo]) -> String {
    if repos.is_empty() {
        return "main".into();
    }
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for r in repos {
        *counts.entry(r.default_branch.as_str()).or_insert(0) += 1;
    }
    let mut best = repos[0].default_branch.as_str();
    let mut best_count = 0usize;
    for r in repos {
        let b = r.default_branch.as_str();
        let c = counts.get(b).copied().unwrap_or(0);
        if c > best_count {
            best = b;
            best_count = c;
        }
    }
    best.to_string()
}

fn format_detection_summary(
    repo_count: usize,
    forge: ForgeKind,
    has_ios: bool,
    default_branch: &str,
    has_worktrees: bool,
) -> String {
    if repo_count == 0 {
        return if has_ios {
            "No git repo · iOS".into()
        } else {
            "No git repo detected".into()
        };
    }
    let mut parts = vec![if repo_count == 1 {
        "1 repo".to_string()
    } else {
        format!("{repo_count} repos")
    }];
    match forge {
        ForgeKind::Github => parts.push("GitHub".into()),
        ForgeKind::Gitlab => parts.push("GitLab".into()),
        ForgeKind::Local => {}
    }
    if has_ios {
        parts.push("iOS".into());
    }
    if default_branch != "main" {
        parts.push(default_branch.to_string());
    }
    if has_worktrees {
        parts.push("worktrees".into());
    }
    if parts.len() == 1 && forge == ForgeKind::Local {
        parts.push("Local".into());
    }
    parts.join(" · ")
}

fn demo_root_dir() -> PathBuf {
    paths::cache_dir().join("demo")
}

fn canonical_demo_root() -> PathBuf {
    let demo = demo_root_dir();
    if let Ok(c) = std::fs::canonicalize(&demo) {
        return c;
    }
    if let Some(parent) = demo.parent()
        && let Ok(c_parent) = std::fs::canonicalize(parent)
    {
        return c_parent.join("demo");
    }
    demo
}

fn is_under_demo_root(ws_root: &Path) -> bool {
    let raw_demo = demo_root_dir();
    let canon_demo = canonical_demo_root();
    if ws_root.starts_with(&raw_demo) || ws_root.starts_with(&canon_demo) {
        return true;
    }
    if let Ok(canon_ws) = std::fs::canonicalize(ws_root) {
        return canon_ws.starts_with(&canon_demo) || canon_ws.starts_with(&raw_demo);
    }
    false
}

fn ensure_flightdeck_gitignore(fd_dir: &Path) -> Result<(), String> {
    let gitignore_path = fd_dir.join(".gitignore");
    if !gitignore_path.exists() {
        paths::write_atomic(&gitignore_path, b"worktrees/\n")
            .map_err(|e| format!("failed to write {}: {e}", gitignore_path.display()))?;
    }
    Ok(())
}

fn ensure_git_info_exclude(root: &Path) {
    let info_dir = root.join(".git/info");
    if !info_dir.is_dir() {
        return;
    }
    let exclude_path = info_dir.join("exclude");
    let existing = std::fs::read_to_string(&exclude_path).unwrap_or_default();
    if existing.lines().any(|line| {
        let trimmed = line.trim();
        trimmed == ".flightdeck/" || trimmed == ".flightdeck"
    }) {
        return;
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(".flightdeck/\n");
    let _ = paths::write_atomic(&exclude_path, updated.as_bytes());
}

fn is_valid_commit_sha(sha: &str) -> bool {
    board_ops::is_safe_git_ref(sha)
        && (4..=64).contains(&sha.len())
        && sha.chars().all(|c| c.is_ascii_hexdigit())
}

fn enforce_agent_column_policy(existing: &[ColumnDef], next: &[ColumnDef]) -> Result<(), String> {
    for old in existing {
        match next.iter().find(|c| c.id == old.id) {
            Some(new_col) => {
                if new_col.gate_hook != old.gate_hook {
                    return Err(format!(
                        "agents cannot change gate_hook on column {:?}",
                        old.id
                    ));
                }
            }
            None if old.gate_hook != GateHook::None => {
                return Err(format!(
                    "agents cannot remove column {:?} with a configured gate_hook",
                    old.id
                ));
            }
            None => {}
        }
    }
    for new_col in next {
        if !existing.iter().any(|c| c.id == new_col.id) && new_col.gate_hook != GateHook::None {
            return Err(format!(
                "agents cannot set gate_hook on new column {:?}",
                new_col.id
            ));
        }
    }

    for (old_idx, old) in existing.iter().enumerate() {
        if old.kind != ColumnKind::Gate {
            continue;
        }
        let Some(new_idx) = next.iter().position(|c| c.id == old.id) else {
            return Err(format!(
                "agents cannot remove or rename existing gate column {:?}",
                old.id
            ));
        };
        let new_col = &next[new_idx];
        if new_col.kind != ColumnKind::Gate {
            return Err(format!(
                "agents cannot retype existing gate column {:?}",
                old.id
            ));
        }
        let old_approve_to = non_empty_opt(old.approve_to.clone());
        if new_col.approve_to != old_approve_to {
            return Err(format!(
                "agents cannot change approve_to on gate column {:?}",
                old.id
            ));
        }
        if old_approve_to.is_none() {
            let old_next_id = existing.get(old_idx + 1).map(|c| c.id.as_str());
            let new_next_id = next.get(new_idx + 1).map(|c| c.id.as_str());
            if old_next_id != new_next_id {
                return Err(format!(
                    "agents cannot alter implicit next column after gate {:?}",
                    old.id
                ));
            }
        }
        let had_done_before = existing[..old_idx]
            .iter()
            .any(|c| c.kind == ColumnKind::Done);
        let has_done_before = next[..new_idx].iter().any(|c| c.kind == ColumnKind::Done);
        if !had_done_before && has_done_before {
            return Err(format!(
                "agents cannot place a done column before gate column {:?}",
                old.id
            ));
        }
    }
    Ok(())
}

fn is_valid_repo_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && name.chars().any(|c| c.is_ascii_alphanumeric())
}

fn is_safe_relative_repo_path(raw: &str) -> bool {
    if raw.is_empty() || raw.starts_with('~') || raw.chars().any(|c| c.is_control() || c == '\0') {
        return false;
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        return false;
    }
    let mut has_component = false;
    for comp in p.components() {
        match comp {
            Component::CurDir | Component::Normal(_) => has_component = true,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    has_component
}

fn validate_repo_specs(repos: Vec<RepoSpec>) -> Result<Vec<RepoSpec>, String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(repos.len());
    for mut repo in repos {
        repo.name = repo.name.trim().to_string();
        repo.path = repo.path.trim().to_string();
        repo.target = repo.target.trim().to_string();
        if !is_valid_repo_name(&repo.name) {
            return Err(format!("invalid repo name {:?}", repo.name));
        }
        if !seen.insert(repo.name.clone()) {
            return Err(format!("duplicate repo name {:?}", repo.name));
        }
        if !is_safe_relative_repo_path(&repo.path) {
            return Err(format!(
                "invalid repo path {:?} for {:?} (must be relative inside workspace root)",
                repo.path, repo.name
            ));
        }
        if !board_ops::is_safe_git_ref(&repo.target) {
            return Err(format!(
                "invalid target git ref {:?} for repo {:?}",
                repo.target, repo.name
            ));
        }
        let repo_name = repo.name.clone();
        repo.after = repo
            .after
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if repo.after.iter().any(|dep| dep == &repo_name) {
            return Err(format!("repo {:?} cannot depend on itself", repo.name));
        }
        out.push(repo);
    }
    Ok(out)
}

fn parse_agent_tool(tool: &str) -> Result<(Vec<String>, &'static str, &'static str), String> {
    match tool.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude code" | "claude-code" => {
            Ok((vec!["claude".into()], "claude", "Claude Code"))
        }
        "codex" => Ok((vec!["codex".into()], "codex", "Codex")),
        "agy" | "antigravity" => Ok((vec!["agy".into()], "agy", "Antigravity")),
        _ => Err(format!(
            "unknown agent tool {tool:?} (expected claude, codex, or agy)"
        )),
    }
}

fn normalize_model_family(raw: &str) -> &'static str {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("claude")
        || lower.contains("anthropic")
        || lower.contains("sonnet")
        || lower.contains("opus")
        || lower.contains("haiku")
    {
        "claude"
    } else if lower.contains("codex")
        || lower.contains("openai")
        || lower.contains("gpt")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
    {
        "codex"
    } else if lower.contains("agy") || lower.contains("antigravity") || lower.contains("gemini") {
        "agy"
    } else {
        "other"
    }
}

fn build_agent_prompt(manifest: &ProjectManifest, col: &ColumnDef, card: &Card) -> String {
    let mut lines = vec![
        format!("Task: {} — {}", card.id, card.title),
        format!("Workspace: {} ({})", manifest.name, manifest.id),
        format!("Stage: {} ({})", col.name, col.id),
    ];
    if col.diff_last_writer {
        let prev = card
            .last_writer_model
            .as_deref()
            .unwrap_or("previous agent");
        lines.push(format!(
            "Role: Cross-model review of work by {prev}. Independently verify correctness, tests, edge cases, and regressions before reporting your verdict."
        ));
    }
    if !col.playbook.trim().is_empty() {
        lines.push(format!("Playbook: {}", col.playbook.trim()));
    }
    if !card.brief.is_empty() {
        lines.push("Brief:".into());
        for item in &card.brief {
            lines.push(format!("- {item}"));
        }
    }
    if manifest.isolation == IsolationMode::SharedTrunk && manifest.allow_parallel_scopes {
        lines.push(
            "Shared-trunk parallel lock: NEVER run `git add -A`. Commit ONLY your card's leased paths via `flightdeck board commit-trunk <repo-dir> \"<message>\" <path1> [path2...]`."
                .into(),
        );
    }
    lines.push(format!(
        "Flightdeck CLI: use `flightdeck board context {}` to inspect this workspace (human gates require human approval).",
        manifest.id
    ));
    if effective_orchestration_mode(manifest) == OrchestrationMode::Coordinator {
        lines.push(format!(
            "If blocked or ambiguous: run `flightdeck board ask {} {} \"<question>\"` and stop your turn to wait for the reply.",
            manifest.id, card.id
        ));
        lines.push(format!(
            "When done: run `flightdeck board report {} {} --verdict pass|fail --sha <sha> --changed \"<1 line>\" --verified \"<1 line>\" --risk \"<1 line>\"`.",
            manifest.id, card.id
        ));
    } else {
        lines.push(format!(
            "When finished, report your verdict and 3-line PO summary:\n  flightdeck board report {} {} --verdict pass|fail --sha <commit-sha> --changed \"<what changed>\" --verified \"<how verified>\" --risk \"<residual risk>\"",
            manifest.id, card.id
        ));
    }
    lines.join("\n")
}

struct DemoWorkspaceSpec {
    id: &'static str,
    manifest: ProjectManifest,
    board: BoardConfig,
    cards: Vec<Card>,
}

fn demo_workspace_specs() -> Vec<DemoWorkspaceSpec> {
    let (mut acme_manifest, mut acme_board) =
        build_preset("multi-repo-pr", "Acme Core").expect("valid preset");
    acme_manifest.id = "acme-core".into();
    acme_manifest.group = "Company".into();
    if let Some(col) = acme_board.columns.iter_mut().find(|c| c.id == "lead_merge") {
        col.gate_hook = GateHook::GhMergeSquash;
    }
    acme_manifest.repos = vec![
        RepoSpec {
            name: "acme-api".into(),
            path: "acme-api".into(),
            target: "main".into(),
            forge: ForgeKind::Github,
            merge: MergeStrategy::Squash,
            after: vec![],
        },
        RepoSpec {
            name: "acme-web".into(),
            path: "acme-web".into(),
            target: "main".into(),
            forge: ForgeKind::Github,
            merge: MergeStrategy::Merge,
            after: vec!["acme-api".into()],
        },
        RepoSpec {
            name: "acme-mock".into(),
            path: "acme-mock".into(),
            target: "main".into(),
            forge: ForgeKind::Github,
            merge: MergeStrategy::Squash,
            after: vec![],
        },
    ];
    let acme_cards = vec![
        Card {
            id: "ACME-12".into(),
            title: "Add bulk CSV export for ledger audit".into(),
            col: "todo".into(),
            scopes: vec!["api".into(), "web".into()],
            needs: vec![],
            owner_machine: None,
            attempt_epoch: 1,
            last_writer_model: None,
            head_sha: None,
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![],
            evidence: vec![],
            screenshots: vec![],
            decisions: vec![],
            brief: vec![
                "Stream filtered ledger entries as UTF-8 CSV without loading full table into memory."
                    .into(),
                "Include request trace ID in export footer.".into(),
            ],
            steps: vec![],
            ..Card::default()
        },
        Card {
            id: "ACME-11".into(),
            title: "Pick settlement retry policy for partial fills".into(),
            col: "po_gate".into(),
            scopes: vec!["api".into()],
            needs: vec![],
            owner_machine: Some("mac-studio".into()),
            attempt_epoch: 1,
            last_writer_model: Some("Claude Code".into()),
            head_sha: None,
            stale_evidence: false,
            hold_reason: Some("Waiting for PO decision".into()),
            tracks: vec![],
            evidence: vec![EvidenceBadge {
                text: "spec lint ok".into(),
                ok: true,
            }],
            screenshots: vec![],
            decisions: vec![DecisionGate {
                id: "D-1".into(),
                title: "Partial fill retry window".into(),
                options: vec![
                    DecisionOption {
                        title: "Immediate exponential backoff (15m cap)".into(),
                        desc: "Lower latency; requires idempotent batch key".into(),
                    },
                    DecisionOption {
                        title: "End-of-hour reconciliation sweep".into(),
                        desc: "Simpler accounting; up to 60m settlement delay".into(),
                    },
                ],
                picked: None,
            }],
            brief: vec![
                "Choose retry cadence before generating settlement worker PR.".into(),
            ],
            steps: vec![CardStep {
                name: "Drafted options".into(),
                status: "ok".into(),
                summary: "2 settlement strategies documented".into(),
                dur: "2m".into(),
                log: "Prepared benchmark estimates for both retry policies.".into(),
            }],
            ..Card::default()
        },
        Card {
            id: "ACME-10".into(),
            title: "Wire cross-margin risk guard into order API".into(),
            col: "build".into(),
            scopes: vec!["api".into(), "web".into()],
            needs: vec![],
            owner_machine: Some("mac-studio".into()),
            attempt_epoch: 2,
            last_writer_model: Some("Claude Code".into()),
            head_sha: Some("c81f4a2".into()),
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![
                ExecTrack {
                    label: "acme-api".into(),
                    status: "active".into(),
                    repo: "acme-api".into(),
                    branch: "fd/acme-10-risk".into(),
                    worktree: ".flightdeck/worktrees/ACME-10".into(),
                    merge: Some(MergeStrategy::Squash),
                    pr: Some("#142".into()),
                    after: vec![],
                    terminal: Some("acme-10-claude".into()),
                },
                ExecTrack {
                    label: "acme-web".into(),
                    status: "queued".into(),
                    repo: "acme-web".into(),
                    branch: "fd/acme-10-web".into(),
                    worktree: String::new(),
                    merge: Some(MergeStrategy::Merge),
                    pr: None,
                    after: vec!["acme-api".into()],
                    terminal: None,
                },
            ],
            evidence: vec![EvidenceBadge {
                text: "unit 64/64".into(),
                ok: true,
            }],
            screenshots: vec![],
            decisions: vec![],
            brief: vec![
                "Enforce per-account exposure ceiling before order submission.".into(),
                "Bounce (epoch 2): Add overflow guard for negative equity.".into(),
            ],
            steps: vec![
                CardStep {
                    name: "Bounce #2".into(),
                    status: "rejected".into(),
                    summary: "Add overflow guard for negative equity".into(),
                    dur: String::new(),
                    log: "Bounced from Lead Merge -> build".into(),
                },
                CardStep {
                    name: "Agent started".into(),
                    status: "running".into(),
                    summary: "Claude Code on mac-studio".into(),
                    dur: "6m".into(),
                    log: "Implementing checked arithmetic and boundary tests.".into(),
                },
            ],
            ..Card::default()
        },
        Card {
            id: "ACME-08".into(),
            title: "Ship role-based API key scoping & audit banner".into(),
            col: "lead_merge".into(),
            scopes: vec!["api".into(), "web".into()],
            needs: vec![],
            owner_machine: Some("mac-studio".into()),
            attempt_epoch: 1,
            last_writer_model: Some("Codex".into()),
            head_sha: Some("a4f91c2".into()),
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![ExecTrack {
                label: "acme-api".into(),
                status: "review".into(),
                repo: "acme-api".into(),
                branch: "fd/acme-08-keys".into(),
                worktree: ".flightdeck/worktrees/ACME-08".into(),
                merge: Some(MergeStrategy::Squash),
                pr: Some("#138".into()),
                after: vec![],
                terminal: None,
            }],
            evidence: vec![
                EvidenceBadge {
                    text: "cargo test 128/128".into(),
                    ok: true,
                },
                EvidenceBadge {
                    text: "playwright 18/18".into(),
                    ok: true,
                },
                EvidenceBadge {
                    text: "cross-review Codex".into(),
                    ok: true,
                },
            ],
            screenshots: vec![
                ScreenshotRef {
                    label: "Key Scope Modal".into(),
                    path: ".flightdeck/evidence/acme-08-modal.png".into(),
                    caption: "Read-only vs write token selector verified".into(),
                },
                ScreenshotRef {
                    label: "Audit Banner".into(),
                    path: ".flightdeck/evidence/acme-08-banner.png".into(),
                    caption: "Expiring token banner rendered in settings".into(),
                },
            ],
            decisions: vec![],
            brief: vec![
                "Scope new API keys to read-only or trade permissions with 90-day rotation."
                    .into(),
            ],
            steps: vec![
                CardStep {
                    name: "Worktree Build".into(),
                    status: "ok".into(),
                    summary: "Claude Code implemented scope middleware".into(),
                    dur: "11m".into(),
                    log: "All 128 backend tests green.".into(),
                },
                CardStep {
                    name: "Cross-Model Review".into(),
                    status: "ok".into(),
                    summary: "Codex verified zero privilege escalation".into(),
                    dur: "4m".into(),
                    log: "Reviewed RBAC checks and Playwright UI captures.".into(),
                },
            ],
            external_ref: Some("gh:acme-corp/acme-api#138".into()),
            summary_changed: Some(
                "Added read-only vs trade RBAC scopes on API key creation and settings audit banner."
                    .into(),
            ),
            summary_verified: Some(
                "128/128 cargo tests, 18/18 Playwright flows, and Codex cross-model security review passed."
                    .into(),
            ),
            summary_risk: Some(
                "Low — existing unscoped keys stay valid during the 90-day rotation window.".into(),
            ),
            ..Card::default()
        },
        Card {
            id: "ACME-07".into(),
            title: "Migrate webhook HMAC signing to SHA-256".into(),
            col: "done".into(),
            scopes: vec!["api".into()],
            needs: vec![],
            owner_machine: Some("mac-studio".into()),
            attempt_epoch: 1,
            last_writer_model: Some("Claude Code".into()),
            head_sha: Some("5d90e11".into()),
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![ExecTrack {
                label: "acme-api".into(),
                status: "merged".into(),
                repo: "acme-api".into(),
                branch: "fd/acme-07-hmac".into(),
                worktree: String::new(),
                merge: Some(MergeStrategy::Squash),
                pr: Some("#134".into()),
                after: vec![],
                terminal: None,
            }],
            evidence: vec![EvidenceBadge {
                text: "ci green".into(),
                ok: true,
            }],
            screenshots: vec![],
            decisions: vec![],
            brief: vec!["Dual-sign headers during 7-day partner rollout.".into()],
            steps: vec![CardStep {
                name: "Approve & Merge".into(),
                status: "ok".into(),
                summary: "Lead Merge -> done".into(),
                dur: String::new(),
                log: "Merged PR #134".into(),
            }],
            ..Card::default()
        },
    ];

    let (mut nova_manifest, nova_board) =
        build_preset("multi-repo-mr", "Nova Ops").expect("valid preset");
    nova_manifest.id = "nova-ops".into();
    nova_manifest.group = "Company".into();
    nova_manifest.repos = vec![
        RepoSpec {
            name: "nova-billing".into(),
            path: "nova-billing".into(),
            target: "stg".into(),
            forge: ForgeKind::Gitlab,
            merge: MergeStrategy::Merge,
            after: vec![],
        },
        RepoSpec {
            name: "nova-ledger".into(),
            path: "nova-ledger".into(),
            target: "stg".into(),
            forge: ForgeKind::Gitlab,
            merge: MergeStrategy::Merge,
            after: vec!["nova-billing".into()],
        },
        RepoSpec {
            name: "nova-portal".into(),
            path: "nova-portal".into(),
            target: "stg".into(),
            forge: ForgeKind::Gitlab,
            merge: MergeStrategy::Merge,
            after: vec![],
        },
    ];
    let nova_cards = vec![
        Card {
            id: "NOVA-108".into(),
            title: "Backfill Q4 invoice tax snapshots".into(),
            col: "backlog".into(),
            scopes: vec!["api".into(), "worker".into()],
            needs: vec![],
            owner_machine: None,
            attempt_epoch: 1,
            last_writer_model: None,
            head_sha: None,
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![],
            evidence: vec![],
            screenshots: vec![],
            decisions: vec![],
            brief: vec!["Idempotent batch backfill with checkpoint resume.".into()],
            steps: vec![],
            ..Card::default()
        },
        Card {
            id: "NOVA-105".into(),
            title: "Sync multi-currency FX rates to billing worker".into(),
            col: "lanes".into(),
            scopes: vec!["worker".into()],
            needs: vec![],
            owner_machine: Some("mac-pro".into()),
            attempt_epoch: 1,
            last_writer_model: Some("Codex".into()),
            head_sha: Some("9b0e321".into()),
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![ExecTrack {
                label: "nova-billing".into(),
                status: "active".into(),
                repo: "nova-billing".into(),
                branch: "mr/nova-105-fx".into(),
                worktree: ".flightdeck/worktrees/NOVA-105".into(),
                merge: Some(MergeStrategy::Merge),
                pr: Some("!84".into()),
                after: vec![],
                terminal: Some("nova-105-codex".into()),
            }],
            evidence: vec![EvidenceBadge {
                text: "gradle test 88/88".into(),
                ok: true,
            }],
            screenshots: vec![],
            decisions: vec![],
            brief: vec!["Refresh hourly FX cache with fallback to last closed rate.".into()],
            steps: vec![CardStep {
                name: "Agent started".into(),
                status: "running".into(),
                summary: "Codex on mac-pro".into(),
                dur: "9m".into(),
                log: "Building MR !84 against stg".into(),
            }],
            ..Card::default()
        },
        Card {
            id: "NOVA-104".into(),
            title: "Release ledger lock migration to staging".into(),
            col: "release_gate".into(),
            scopes: vec!["api".into(), "infra".into()],
            needs: vec![],
            owner_machine: Some("mac-pro".into()),
            attempt_epoch: 2,
            last_writer_model: Some("Claude Code".into()),
            head_sha: Some("7c2d09e".into()),
            stale_evidence: true,
            hold_reason: None,
            tracks: vec![ExecTrack {
                label: "nova-ledger".into(),
                status: "review".into(),
                repo: "nova-ledger".into(),
                branch: "mr/nova-104-lock".into(),
                worktree: ".flightdeck/worktrees/NOVA-104".into(),
                merge: Some(MergeStrategy::Merge),
                pr: Some("!79".into()),
                after: vec![],
                terminal: None,
            }],
            evidence: vec![
                EvidenceBadge {
                    text: "unit 112/112".into(),
                    ok: true,
                },
                EvidenceBadge {
                    text: "stg smoke outdated".into(),
                    ok: false,
                },
            ],
            screenshots: vec![],
            decisions: vec![],
            brief: vec![
                "Rebased onto stg after DDL lock patch; re-run smoke check before tagging.".into(),
            ],
            steps: vec![CardStep {
                name: "Bounce #2".into(),
                status: "rejected".into(),
                summary: "Rebase onto latest stg and re-verify migration".into(),
                dur: String::new(),
                log: "Evidence invalidated after stg rebase.".into(),
            }],
            ..Card::default()
        },
    ];

    let (mut luma_manifest, luma_board) =
        build_preset("monorepo-ui", "Luma App").expect("valid preset");
    luma_manifest.id = "luma-app".into();
    luma_manifest.group = "Personal".into();
    let luma_cards = vec![
        Card {
            id: "LUMA-15".into(),
            title: "Add keyboard shortcut sheet for triage view".into(),
            col: "open".into(),
            scopes: vec!["web".into()],
            needs: vec![],
            owner_machine: None,
            attempt_epoch: 1,
            last_writer_model: None,
            head_sha: None,
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![],
            evidence: vec![],
            screenshots: vec![],
            decisions: vec![],
            brief: vec!["Press `?` to open compact modal listing board shortcuts.".into()],
            steps: vec![],
            ..Card::default()
        },
        Card {
            id: "LUMA-14".into(),
            title: "Approve calm dark theme for mobile composer".into(),
            col: "design_gate".into(),
            scopes: vec!["mobile".into()],
            needs: vec![],
            owner_machine: Some("mac-studio".into()),
            attempt_epoch: 1,
            last_writer_model: Some("Antigravity".into()),
            head_sha: Some("f31a88c".into()),
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![],
            evidence: vec![EvidenceBadge {
                text: "contrast AA pass".into(),
                ok: true,
            }],
            screenshots: vec![ScreenshotRef {
                label: "Composer Dark Mock".into(),
                path: ".flightdeck/evidence/luma-14-composer.png".into(),
                caption: "Zero-border lane polish with hairline cards".into(),
            }],
            decisions: vec![],
            brief: vec!["Confirm typography scale before implementing native sheet.".into()],
            steps: vec![CardStep {
                name: "UI Spec Capture".into(),
                status: "ok".into(),
                summary: "Generated interactive prototype screenshot".into(),
                dur: "3m".into(),
                log: "Verified contrast ratios across dark surfaces.".into(),
            }],
            ..Card::default()
        },
        Card {
            id: "LUMA-12".into(),
            title: "Stream offline draft sync over WebSocket".into(),
            col: "wt_build".into(),
            scopes: vec!["be".into(), "mobile".into()],
            needs: vec![],
            owner_machine: Some("mac-studio".into()),
            attempt_epoch: 1,
            last_writer_model: Some("Claude Code".into()),
            head_sha: Some("42bb190".into()),
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![ExecTrack {
                label: "luma-app".into(),
                status: "active".into(),
                repo: "luma-app".into(),
                branch: "fd/luma-12-sync".into(),
                worktree: ".flightdeck/worktrees/LUMA-12".into(),
                merge: Some(MergeStrategy::Merge),
                pr: Some("#47".into()),
                after: vec![],
                terminal: Some("luma-12-claude".into()),
            }],
            evidence: vec![EvidenceBadge {
                text: "vitest 51/51".into(),
                ok: true,
            }],
            screenshots: vec![],
            decisions: vec![],
            brief: vec!["Queue edits locally and replay cleanly on reconnect.".into()],
            steps: vec![CardStep {
                name: "Agent started".into(),
                status: "running".into(),
                summary: "Claude Code on mac-studio".into(),
                dur: "8m".into(),
                log: "Adding conflict resolver tests.".into(),
            }],
            ..Card::default()
        },
    ];

    let (mut shop_manifest, shop_board) =
        build_preset("shared-trunk", "Shop Trunk").expect("valid preset");
    shop_manifest.id = "shop-trunk".into();
    shop_manifest.group = "Personal".into();
    let shop_cards = vec![
        Card {
            id: "SHOP-31".into(),
            title: "Cache barcode lookup during offline checkout".into(),
            col: "ready".into(),
            scopes: vec!["mobile".into()],
            needs: vec![],
            owner_machine: None,
            attempt_epoch: 1,
            last_writer_model: None,
            head_sha: None,
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![],
            evidence: vec![],
            screenshots: vec![],
            decisions: vec![],
            brief: vec!["Persist last 5k SKU barcodes in SQLite for zero-latency scans.".into()],
            steps: vec![],
            ..Card::default()
        },
        Card {
            id: "SHOP-28".into(),
            title: "Fix iOS receipt printer reconnect race".into(),
            col: "verify".into(),
            scopes: vec!["mobile".into()],
            needs: vec![],
            owner_machine: Some("mac-studio".into()),
            attempt_epoch: 3,
            last_writer_model: Some("Codex".into()),
            head_sha: Some("19cd77a".into()),
            stale_evidence: false,
            hold_reason: Some("Loop limit reached (3 attempts) — needs human review".into()),
            tracks: vec![ExecTrack {
                label: "shop-trunk".into(),
                status: "active".into(),
                repo: "shop-trunk".into(),
                branch: "master".into(),
                worktree: String::new(),
                merge: Some(MergeStrategy::Trunk),
                pr: None,
                after: vec![],
                terminal: None,
            }],
            evidence: vec![EvidenceBadge {
                text: "xcuitest flaky 1/5".into(),
                ok: false,
            }],
            screenshots: vec![],
            decisions: vec![],
            brief: vec!["Bluetooth reconnect callback races with foreground resume.".into()],
            steps: vec![CardStep {
                name: "Circuit breaker".into(),
                status: "hold".into(),
                summary: "Loop limit reached (3 attempts) — needs human review".into(),
                dur: String::new(),
                log: "Auto-held at attempt_epoch 3 (limit 3)".into(),
            }],
            ..Card::default()
        },
        Card {
            id: "SHOP-27".into(),
            title: "Add daily cash drawer variance alert".into(),
            col: "commit_gate".into(),
            scopes: vec!["finance".into(), "web".into()],
            needs: vec![],
            owner_machine: Some("mac-studio".into()),
            attempt_epoch: 1,
            last_writer_model: Some("Claude Code".into()),
            head_sha: Some("e91b44a".into()),
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![ExecTrack {
                label: "shop-trunk".into(),
                status: "review".into(),
                repo: "shop-trunk".into(),
                branch: "master".into(),
                worktree: String::new(),
                merge: Some(MergeStrategy::Trunk),
                pr: None,
                after: vec![],
                terminal: None,
            }],
            evidence: vec![
                EvidenceBadge {
                    text: "e2e checkout 14/14".into(),
                    ok: true,
                },
                EvidenceBadge {
                    text: "diff scoped 4 files".into(),
                    ok: true,
                },
            ],
            screenshots: vec![],
            decisions: vec![],
            brief: vec!["Highlight shift variance above threshold before shift close.".into()],
            steps: vec![CardStep {
                name: "Verify & E2E".into(),
                status: "ok".into(),
                summary: "All 14 checkout scenarios passed".into(),
                dur: "5m".into(),
                log: "Ready for scoped trunk commit.".into(),
            }],
            ..Card::default()
        },
        Card {
            id: "SHOP-25".into(),
            title: "Fix cart subtotal rounding for zero-decimal currencies".into(),
            col: "closed".into(),
            scopes: vec!["finance".into()],
            needs: vec![],
            owner_machine: Some("mac-studio".into()),
            attempt_epoch: 1,
            last_writer_model: Some("Claude Code".into()),
            head_sha: Some("08fe219".into()),
            stale_evidence: false,
            hold_reason: None,
            tracks: vec![],
            evidence: vec![EvidenceBadge {
                text: "unit 92/92".into(),
                ok: true,
            }],
            screenshots: vec![],
            decisions: vec![],
            brief: vec!["Round JPY/VND line items at integer minor units.".into()],
            steps: vec![CardStep {
                name: "Commit & Close".into(),
                status: "ok".into(),
                summary: "Lead Commit Gate -> closed".into(),
                dur: String::new(),
                log: "Committed cleanly to master.".into(),
            }],
            ..Card::default()
        },
    ];

    vec![
        DemoWorkspaceSpec {
            id: "acme-core",
            manifest: acme_manifest,
            board: acme_board,
            cards: acme_cards,
        },
        DemoWorkspaceSpec {
            id: "nova-ops",
            manifest: nova_manifest,
            board: nova_board,
            cards: nova_cards,
        },
        DemoWorkspaceSpec {
            id: "luma-app",
            manifest: luma_manifest,
            board: luma_board,
            cards: luma_cards,
        },
        DemoWorkspaceSpec {
            id: "shop-trunk",
            manifest: shop_manifest,
            board: shop_board,
            cards: shop_cards,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "flightdeck-board-{label}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn column_kind_external_state_maps_four_to_three() {
        assert_eq!(ColumnKind::Queue.external_state(), "Todo");
        assert_eq!(ColumnKind::Active.external_state(), "In Progress");
        assert_eq!(ColumnKind::Gate.external_state(), "In Progress");
        assert_eq!(ColumnKind::Done.external_state(), "Done");
    }

    #[test]
    fn board_store_full_lifecycle_bounce_stale_revalidate_approve_and_columns() {
        let root = temp_dir("lifecycle");
        let ws_dir = root.join("bfg");
        std::fs::create_dir_all(&ws_dir).unwrap();

        let changes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&changes);
        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );

        let manifest = store
            .init_and_register(&ws_dir, "bfg-strict", Some("BFG"), None)
            .unwrap();
        assert_eq!(manifest.id, "bfg");
        assert_eq!(manifest.group, "Company");

        let again = init_workspace(&ws_dir, "shopms-trunk", Some("Other"), None).unwrap();
        assert_eq!(again.id, "bfg");
        assert_eq!(again.isolation, IsolationMode::WorktreePr);

        let mut card = store
            .create_card(
                "bfg",
                None,
                "Add risk margin calc",
                None,
                vec!["api".into()],
                Some("Line 1\nLine 2"),
            )
            .unwrap();
        assert_eq!(card.id, "BFG-1");
        assert_eq!(card.col, "todo");
        assert_eq!(card.attempt_epoch, 1);
        assert_eq!(card.brief, vec!["Line 1", "Line 2"]);

        assert!(
            store
                .create_card("bfg", Some("../escape"), "Bad", None, vec![], None)
                .is_err()
        );
        assert!(
            store
                .create_card("bfg", Some("BFG-1"), "Dup", None, vec![], None)
                .is_err()
        );

        store
            .move_card_as("bfg", "BFG-1", "lead_merge", Actor::Human)
            .unwrap();
        card.col = "lead_merge".into();
        card.head_sha = Some("aaa111".into());
        card.tracks.push(ExecTrack {
            label: "api".into(),
            status: "review".into(),
            repo: "bfg-fo-api".into(),
            branch: "feat/BFG-1-margin".into(),
            worktree: "/tmp/wt/bfg-BFG-1".into(),
            merge: Some(MergeStrategy::Squash),
            pr: Some("#42".into()),
            after: vec![],
            terminal: Some("term-1".into()),
        });
        store.save_card("bfg", &card).unwrap();

        let v_gate = store.view_json();
        assert_eq!(v_gate["all_gates"].as_array().unwrap().len(), 1);
        assert_eq!(v_gate["all_gates"][0]["card_id"], "BFG-1");
        assert_eq!(v_gate["all_gates"][0]["col_id"], "lead_merge");
        assert_eq!(v_gate["all_gates"][0]["pending_decisions"], 0);

        let bounced = store
            .bounce_card("bfg", "BFG-1", Some("Missing overflow test"))
            .unwrap();
        assert_eq!(bounced.col, "build");
        assert_eq!(bounced.attempt_epoch, 2);
        assert!(bounced.stale_evidence);
        assert_eq!(bounced.tracks.len(), 1);
        assert_eq!(bounced.tracks[0].worktree, "/tmp/wt/bfg-BFG-1");
        assert!(
            bounced
                .brief
                .iter()
                .any(|b| b.contains("Missing overflow test"))
        );
        assert!(
            bounced
                .steps
                .iter()
                .any(|s| s.status == "rejected" && s.summary.contains("Missing overflow test"))
        );

        store
            .move_card_as("bfg", "BFG-1", "lead_merge", Actor::Human)
            .unwrap();
        let err = store
            .approve_card_with_hook("bfg", "BFG-1", HashMap::new(), Actor::Human, false)
            .unwrap_err();
        assert!(err.contains("stale"), "expected stale error, got: {err}");

        let revalidated = store
            .revalidate_card_opt(
                "bfg",
                "BFG-1",
                Some("bbb222"),
                Some(vec![EvidenceBadge {
                    text: "vitest 42/42".into(),
                    ok: true,
                }]),
                None,
            )
            .unwrap();
        assert!(!revalidated.stale_evidence);
        assert_eq!(revalidated.head_sha.as_deref(), Some("bbb222"));

        let (approved, _) = store
            .approve_card_with_hook("bfg", "BFG-1", HashMap::new(), Actor::Human, false)
            .unwrap();
        assert_eq!(approved.col, "done");
        assert_eq!(approved.tracks.len(), 1);
        assert_eq!(approved.tracks[0].worktree, "/tmp/wt/bfg-BFG-1");
        assert!(
            store.view_json()["all_gates"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let mut po_card = store
            .create_card(
                "bfg",
                None,
                "Choose settlement currency",
                Some("po_gate"),
                vec![],
                None,
            )
            .unwrap();
        po_card.hold_reason = Some("Awaiting PO choice".into());
        po_card.decisions.push(DecisionGate {
            id: "OD-12".into(),
            title: "Base currency".into(),
            options: vec![
                DecisionOption {
                    title: "USD".into(),
                    desc: "Single base".into(),
                },
                DecisionOption {
                    title: "Multi-CCY".into(),
                    desc: "Per account".into(),
                },
            ],
            picked: None,
        });
        write_card(&ws_dir, &po_card).unwrap();
        let v_po = store.view_json();
        assert_eq!(v_po["all_gates"][0]["pending_decisions"], 1);
        assert!(
            store
                .approve_card_with_hook("bfg", &po_card.id, HashMap::new(), Actor::Human, false)
                .is_err()
        );
        let (picked, _) = store
            .approve_card_with_hook(
                "bfg",
                &po_card.id,
                HashMap::from([("OD-12".into(), 1)]),
                Actor::Human,
                false,
            )
            .unwrap();
        assert_eq!(picked.col, "build");
        assert_eq!(picked.decisions[0].picked, Some(1));
        assert!(picked.hold_reason.is_none());
        assert!(picked.brief.iter().any(|b| b.contains("Multi-CCY")));

        let too_few = store.save_columns_checked(
            "bfg",
            vec![col_def("only", "Only", ColumnKind::Queue)],
            false,
            Actor::Human,
        );
        assert!(too_few.is_err());

        store
            .save_columns_checked(
                "bfg",
                vec![
                    col_def("backlog", "Backlog", ColumnKind::Queue),
                    col_def("done", "Done", ColumnKind::Done),
                ],
                false,
                Actor::Human,
            )
            .unwrap();
        let after_cols = store.view_json();
        let cards = after_cols["workspaces"][0]["cards"].as_array().unwrap();
        let t1 = cards.iter().find(|c| c["id"] == "BFG-1").unwrap();
        let t2 = cards.iter().find(|c| c["id"] == "BFG-2").unwrap();
        assert_eq!(t1["col"], "done");
        assert_eq!(
            t2["col"], "backlog",
            "orphaned card must migrate to fallback"
        );

        assert!(!store.check_hot_reload());
        let ext_card = Card {
            id: "EXT-1".into(),
            title: "External card".into(),
            col: "backlog".into(),
            ..Card::default()
        };
        write_typed_json(&ws_dir.join(".flightdeck/tasks/EXT-1.json"), &ext_card).unwrap();
        assert!(store.check_hot_reload());
        assert!(!store.check_hot_reload());
        assert!(changes.load(Ordering::SeqCst) > 0);

        let mut held = store
            .create_card(
                "bfg",
                None,
                "Release train hold",
                Some("backlog"),
                vec![],
                None,
            )
            .unwrap();
        held.hold_reason = Some("Waiting for stg E2E".into());
        write_card(&ws_dir, &held).unwrap();
        let hold_err = store
            .approve_card_with_hook("bfg", &held.id, HashMap::new(), Actor::Human, false)
            .unwrap_err();
        assert!(hold_err.contains("hold"), "expected hold error: {hold_err}");

        let lock_file = root.join("locks/heavy");
        std::fs::create_dir_all(lock_file.parent().unwrap()).unwrap();
        let cfg = MachineConfig {
            machine_id: "pc-test".into(),
            heavy_lock: lock_file.to_string_lossy().into_owned(),
            ..Default::default()
        };
        store.save_machine(cfg).unwrap();
        assert_eq!(store.view_json()["machine"]["heavy_locked"], false);
        assert!(!store.check_hot_reload());
        std::fs::write(&lock_file, "locked").unwrap();
        assert!(store.check_hot_reload());
        assert_eq!(store.view_json()["machine"]["heavy_locked"], true);
        assert!(!store.check_hot_reload());
        std::fs::remove_file(&lock_file).unwrap();
        assert!(store.check_hot_reload());
        assert_eq!(store.view_json()["machine"]["heavy_locked"], false);

        let overlaps = store.scan_overlaps("bfg").unwrap();
        assert!(overlaps.is_empty());
        assert!(
            store.view_json()["workspaces"][0]["overlaps"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        store.unregister_workspace("bfg").unwrap();
        assert!(
            store.view_json()["workspaces"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn approve_card_respects_hold_after_resolved_decisions_and_ignores_blank_hold() {
        let root = temp_dir("hold-decisions");
        let ws_dir = root.join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .init_and_register(&ws_dir, "bfg-strict", Some("ws"), None)
            .unwrap();

        let mut frozen = store
            .create_card(
                "ws",
                Some("T-9"),
                "Prod freeze card",
                Some("lead_merge"),
                vec![],
                None,
            )
            .unwrap();
        frozen.decisions.push(DecisionGate {
            id: "OD-1".into(),
            title: "Already picked".into(),
            options: vec![DecisionOption {
                title: "A".into(),
                desc: String::new(),
            }],
            picked: Some(0),
        });
        frozen.hold_reason = Some("PROD FREEZE".into());
        write_card(&ws_dir, &frozen).unwrap();

        let v = store.view_json();
        assert_eq!(v["all_gates"][0]["pending_decisions"], 0);
        let err = store
            .approve_card_with_hook("ws", "T-9", HashMap::new(), Actor::Human, false)
            .unwrap_err();
        assert!(err.contains("PROD FREEZE"), "unexpected error: {err}");

        let mut blank_hold = store
            .create_card(
                "ws",
                Some("T-10"),
                "Whitespace hold",
                Some("lead_merge"),
                vec![],
                None,
            )
            .unwrap();
        blank_hold.hold_reason = Some("   ".into());
        write_card(&ws_dir, &blank_hold).unwrap();
        let (approved, _) = store
            .approve_card_with_hook("ws", "T-10", HashMap::new(), Actor::Human, false)
            .unwrap();
        assert_eq!(approved.col, "done");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_card_refuses_invalid_or_colliding_ids_and_register_rejects_duplicate_workspace_id() {
        let root = temp_dir("collisions");
        let work_api = root.join("work/api");
        let personal_api = root.join("personal/api");
        std::fs::create_dir_all(&work_api).unwrap();
        std::fs::create_dir_all(&personal_api).unwrap();

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .init_and_register(&work_api, "default", None, None)
            .unwrap();
        let dup_ws = store.init_and_register(&personal_api, "default", None, None);
        assert!(dup_ws.is_err());
        let workspaces = store.view_json()["workspaces"].as_array().unwrap().clone();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(
            workspaces[0]["root"],
            std::fs::canonicalize(&work_api)
                .unwrap()
                .to_string_lossy()
                .as_ref()
        );

        let orig = store
            .create_card("api", Some("A-B"), "Original", None, vec![], None)
            .unwrap();
        for bad_id in ["A:B", " A-B", "A-B ", ".A-B", "-A-B", "A..B"] {
            let mut bad = orig.clone();
            bad.id = bad_id.into();
            bad.title = "Clobbered".into();
            assert!(
                store.save_card("api", &bad).is_err(),
                "expected rejection for {bad_id:?}"
            );
        }
        let mut wrong_file = orig.clone();
        wrong_file.id = "OTHER".into();
        write_typed_json(&work_api.join(".flightdeck/tasks/OTHER.json"), &orig).unwrap();
        assert!(store.save_card("api", &wrong_file).is_err());

        let loaded = load_card_with_path(&work_api, "A-B").unwrap().0;
        assert_eq!(loaded.title, "Original");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn all_presets_initialize_with_valid_column_targets() {
        let root = temp_dir("presets");
        for preset in [
            "bfg-strict",
            "greennation-gitlab",
            "postluma-monolith",
            "shopms-trunk",
            "default",
        ] {
            let dir = root.join(preset);
            std::fs::create_dir_all(&dir).unwrap();
            let manifest = init_workspace(&dir, preset, None, None).unwrap();
            assert!(!manifest.id.is_empty());
            let board = load_board(&dir).unwrap();
            assert!(board.columns.len() >= 4);
            let ids: HashSet<&str> = board.columns.iter().map(|c| c.id.as_str()).collect();
            for col in &board.columns {
                if let Some(to) = &col.approve_to {
                    assert!(
                        ids.contains(to.as_str()),
                        "{preset}: invalid approve_to {to}"
                    );
                }
                if let Some(to) = &col.bounce_to {
                    assert!(
                        ids.contains(to.as_str()),
                        "{preset}: invalid bounce_to {to}"
                    );
                }
            }
        }
        let missing = root.join("does-not-exist");
        let missing_err = init_workspace(&missing, "default", None, None).unwrap_err();
        assert!(missing_err.contains("does not exist"), "err: {missing_err}");
        assert!(!missing.exists());

        let bad_dir = root.join("bad");
        std::fs::create_dir_all(&bad_dir).unwrap();
        let bad_err = init_workspace(&bad_dir, "nonexistent", None, None).unwrap_err();
        assert!(bad_err.contains("unknown board preset"), "err: {bad_err}");
        assert!(!bad_dir.join(".flightdeck").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    fn run_git_test(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_git_repo(dir: &Path, branch: &str, origin: Option<&str>) {
        std::fs::create_dir_all(dir).unwrap();
        run_git_test(dir, &["init", "-b", branch]);
        run_git_test(dir, &["config", "user.email", "dev@flightdeck.test"]);
        run_git_test(dir, &["config", "user.name", "Flightdeck Test"]);
        if let Some(url) = origin {
            run_git_test(dir, &["remote", "add", "origin", url]);
        }
    }

    #[test]
    fn detect_workspace_covers_multi_repo_gitlab_github_ios_worktrees_and_read_only() {
        let root = temp_dir("detect");

        let missing = root.join("missing-folder");
        let missing_rep = detect_workspace(&missing);
        assert!(!missing_rep.exists);
        assert!(!missing.exists());
        assert_eq!(missing_rep.suggested_preset, "simple");

        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let empty_rep = detect_workspace(&empty);
        assert!(empty_rep.exists);
        assert!(!empty_rep.has_board);
        assert_eq!(empty_rep.repo_count, 0);
        assert_eq!(empty_rep.suggested_preset, "simple");
        assert_eq!(empty_rep.suggested_group, "Personal");
        assert_eq!(empty_rep.summary, "No git repo detected");
        assert!(!empty.join(".flightdeck").exists());

        let multi_gh = root.join("work/acme-suite");
        std::fs::create_dir_all(&multi_gh).unwrap();
        for name in ["api", "web", "mock"] {
            init_git_repo(
                &multi_gh.join(name),
                "main",
                Some(&format!("git@github.com:acme-corp/{name}.git")),
            );
        }
        init_git_repo(&multi_gh.join(".hidden"), "main", None);
        init_git_repo(&multi_gh.join("node_modules"), "main", None);
        init_git_repo(&multi_gh.join("target"), "main", None);

        let gh_rep = detect_workspace(&multi_gh);
        assert!(gh_rep.exists);
        assert!(!gh_rep.has_board);
        assert_eq!(gh_rep.repo_count, 3);
        assert_eq!(gh_rep.forge, ForgeKind::Github);
        assert_eq!(gh_rep.default_branch, "main");
        assert_eq!(gh_rep.suggested_preset, "multi-repo-pr");
        assert_eq!(gh_rep.suggested_group, "Company");
        assert_eq!(gh_rep.summary, "3 repos · GitHub");
        assert!(!multi_gh.join(".flightdeck").exists());

        let multi_gl = root.join("nova-suite");
        for name in ["billing", "ledger"] {
            init_git_repo(
                &multi_gl.join(name),
                "stg",
                Some(&format!("git@gitlab.nova.internal:team/{name}.git")),
            );
        }
        let gl_rep = detect_workspace(&multi_gl);
        assert_eq!(gl_rep.repo_count, 2);
        assert_eq!(gl_rep.forge, ForgeKind::Gitlab);
        assert_eq!(gl_rep.default_branch, "stg");
        assert_eq!(gl_rep.suggested_preset, "multi-repo-mr");
        assert_eq!(gl_rep.suggested_group, "Company");

        let mono = root.join("luma");
        init_git_repo(&mono, "main", Some("git@github.com:alice/luma.git"));
        let mono_rep = detect_workspace(&mono);
        assert_eq!(mono_rep.repo_count, 1);
        assert_eq!(mono_rep.repos[0].path, ".");
        assert_eq!(mono_rep.suggested_preset, "monorepo-ui");
        assert_eq!(mono_rep.suggested_group, "Personal");
        assert!(!mono_rep.has_board);
        init_workspace(&mono, "monorepo-ui", None, None).unwrap();
        assert!(detect_workspace(&mono).has_board);

        let ios_trunk = root.join("shop");
        init_git_repo(&ios_trunk, "master", None);
        std::fs::create_dir_all(ios_trunk.join("ios")).unwrap();
        let ios_rep = detect_workspace(&ios_trunk);
        assert_eq!(ios_rep.repo_count, 1);
        assert!(ios_rep.has_ios);
        assert_eq!(ios_rep.default_branch, "master");
        assert_eq!(ios_rep.suggested_preset, "shared-trunk");
        assert_eq!(ios_rep.summary, "1 repo · iOS · master");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn all_generic_presets_and_legacy_aliases_validate_cleanly() {
        let root = temp_dir("generic-presets");
        for preset in [
            "simple",
            "multi-repo-pr",
            "multi-repo-mr",
            "monorepo-ui",
            "shared-trunk",
            "default",
            "bfg-strict",
            "greennation-gitlab",
            "postluma-monolith",
            "shopms-trunk",
        ] {
            let dir = root.join(preset);
            std::fs::create_dir_all(&dir).unwrap();
            let manifest = init_workspace(&dir, preset, None, None).unwrap();
            assert_eq!(manifest.max_attempts, 3);
            assert!(manifest.state_repo.is_none());
            let board = load_board(&dir).unwrap();
            assert!(validate_columns(&board.columns).is_ok());
            if preset == "simple" || preset == "default" {
                let names: Vec<&str> = board.columns.iter().map(|c| c.name.as_str()).collect();
                assert_eq!(names, vec!["Todo", "Doing", "Review", "Done"]);
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    pub(crate) static CACHE_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn demo_sandbox_init_and_clear_isolated_under_cache_dir() {
        struct CacheEnvGuard(Option<String>);
        impl Drop for CacheEnvGuard {
            fn drop(&mut self) {
                // SAFETY: guarded by `CACHE_ENV_LOCK` for the lifetime of this test.
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("FLIGHTDECK_CACHE_DIR", v),
                        None => std::env::remove_var("FLIGHTDECK_CACHE_DIR"),
                    }
                }
            }
        }

        let _env_lock = CACHE_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = temp_dir("demo-sandbox");
        let cache_dir = root.join("cache");
        let user_ws = root.join("real-project");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&user_ws).unwrap();

        let prev = std::env::var("FLIGHTDECK_CACHE_DIR").ok();
        let _guard = CacheEnvGuard(prev);
        // SAFETY: guarded by `CACHE_ENV_LOCK` and restored by `CacheEnvGuard`.
        unsafe {
            std::env::set_var("FLIGHTDECK_CACHE_DIR", &cache_dir);
        }

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .init_and_register(&user_ws, "simple", Some("Real Project"), Some("Personal"))
            .unwrap();

        let ids = store.init_demo().unwrap();
        assert_eq!(ids, vec!["acme-core", "nova-ops", "luma-app", "shop-trunk"]);
        assert!(
            cache_dir
                .join("demo/acme-core/.flightdeck/project.json")
                .is_file()
        );

        let view = store.view_json();
        let workspaces = view["workspaces"].as_array().unwrap();
        assert_eq!(workspaces.len(), 5);

        let real_view = workspaces
            .iter()
            .find(|w| w["id"] == "real-project")
            .unwrap();
        assert_eq!(real_view["is_demo"], false);

        let mut company_demos = 0usize;
        let mut personal_demos = 0usize;
        let mut has_queue = false;
        let mut has_active_track = false;
        let mut has_epoch2 = false;
        let mut has_po_decision = false;
        let mut has_ready_gate_with_shots = false;
        let mut has_stale_gate = false;
        let mut has_hold = false;

        for ws in workspaces.iter().filter(|w| w["is_demo"] == true) {
            if ws["group"] == "Company" {
                company_demos += 1;
            } else if ws["group"] == "Personal" {
                personal_demos += 1;
            }
            let cols = ws["columns"].as_array().unwrap();
            let col_kind = |id: &str| {
                cols.iter()
                    .find(|c| c["id"] == id)
                    .and_then(|c| c["kind"].as_str())
                    .unwrap_or("")
            };
            for card in ws["cards"].as_array().unwrap() {
                let kind = col_kind(card["col"].as_str().unwrap_or(""));
                if kind == "queue" {
                    has_queue = true;
                }
                if kind == "active" && !card["tracks"].as_array().unwrap().is_empty() {
                    has_active_track = true;
                }
                if card["attempt_epoch"].as_u64().unwrap_or(1) >= 2 {
                    has_epoch2 = true;
                }
                if kind == "gate"
                    && card["decisions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|d| d["picked"].is_null())
                {
                    has_po_decision = true;
                }
                if kind == "gate"
                    && card["stale_evidence"] == false
                    && card["hold_reason"].is_null()
                    && !card["evidence"].as_array().unwrap().is_empty()
                    && !card["screenshots"].as_array().unwrap().is_empty()
                {
                    has_ready_gate_with_shots = true;
                }
                if kind == "gate" && card["stale_evidence"] == true {
                    has_stale_gate = true;
                }
                if card["hold_reason"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    has_hold = true;
                }
            }
        }
        assert_eq!(company_demos, 2);
        assert_eq!(personal_demos, 2);
        assert!(has_queue);
        assert!(has_active_track);
        assert!(has_epoch2);
        assert!(has_po_decision);
        assert!(has_ready_gate_with_shots);
        assert!(has_stale_gate);
        assert!(has_hold);

        let needs = view["all_needs"].as_array().unwrap();
        assert!(needs.iter().any(|n| n["needs_kind"] == "decide"));
        assert!(needs.iter().any(|n| n["needs_kind"] == "approve"));
        assert!(needs.iter().any(|n| n["needs_kind"] == "fix"));

        store.clear_demo().unwrap();
        assert!(!cache_dir.join("demo").exists());
        let after = store.view_json();
        let after_ws = after["workspaces"].as_array().unwrap();
        assert_eq!(after_ws.len(), 1);
        assert_eq!(after_ws[0]["id"], "real-project");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn schema_validate_columns_patch_project_dry_run_and_scoped_context() {
        let schema = board_schema_json();
        assert_eq!(schema["version"], "0.4");
        assert_eq!(schema["bounds"]["min_columns"], 2);
        assert_eq!(schema["bounds"]["max_columns"], 12);
        assert_eq!(schema["bounds"]["max_attempts_min"], 1);
        assert_eq!(schema["bounds"]["max_attempts_max"], 10);
        assert!(!schema["ai_allowed_actions"].as_array().unwrap().is_empty());
        assert!(!schema["human_only_actions"].as_array().unwrap().is_empty());

        assert!(validate_columns(&[col_def("todo", "Todo", ColumnKind::Queue)]).is_err());
        let too_many: Vec<ColumnDef> = (0..13)
            .map(|i| {
                col_def(
                    &format!("c{i}"),
                    &format!("Col {i}"),
                    if i == 0 {
                        ColumnKind::Queue
                    } else if i == 12 {
                        ColumnKind::Done
                    } else {
                        ColumnKind::Active
                    },
                )
            })
            .collect();
        assert!(validate_columns(&too_many).is_err());
        assert!(
            validate_columns(&[
                col_def("bad id!", "Bad", ColumnKind::Queue),
                col_def("done", "Done", ColumnKind::Done),
            ])
            .is_err()
        );
        assert!(
            validate_columns(&[
                col_def("todo", "   ", ColumnKind::Queue),
                col_def("done", "Done", ColumnKind::Done),
            ])
            .is_err()
        );
        assert!(
            validate_columns(&[
                col_def("a", "A", ColumnKind::Active),
                col_def("done", "Done", ColumnKind::Done),
            ])
            .is_err()
        );
        assert!(
            validate_columns(&[
                col_def("todo", "Todo", ColumnKind::Queue),
                col_def("a", "A", ColumnKind::Active),
            ])
            .is_err()
        );
        let mut self_ref = col_def("gate", "Gate", ColumnKind::Gate);
        self_ref.approve_to = Some("gate".into());
        assert!(
            validate_columns(&[
                col_def("todo", "Todo", ColumnKind::Queue),
                self_ref,
                col_def("done", "Done", ColumnKind::Done),
            ])
            .is_err()
        );
        let mut missing_ref = col_def("gate", "Gate", ColumnKind::Gate);
        missing_ref.bounce_to = Some("ghost".into());
        assert!(
            validate_columns(&[
                col_def("todo", "Todo", ColumnKind::Queue),
                missing_ref,
                col_def("done", "Done", ColumnKind::Done),
            ])
            .is_err()
        );

        let root = temp_dir("schema-patch");
        let ws_a = root.join("alpha");
        let ws_b = root.join("beta");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .init_and_register(&ws_a, "simple", Some("Alpha"), Some("Company"))
            .unwrap();
        store
            .init_and_register(&ws_b, "simple", Some("Beta Secret"), Some("Personal"))
            .unwrap();

        let v_before = store.version();
        let dry_cols = store
            .save_columns_checked(
                "alpha",
                vec![
                    col_def("q", "Queue", ColumnKind::Queue),
                    col_def("d", "Done", ColumnKind::Done),
                ],
                true,
                Actor::Human,
            )
            .unwrap();
        assert_eq!(dry_cols.len(), 2);
        assert_eq!(store.version(), v_before);
        assert_eq!(load_board(&ws_a).unwrap().columns.len(), 4);

        assert!(
            serde_json::from_value::<ProjectPatch>(json!({"profile": "hijack"})).is_err(),
            "patch must reject profile mutation"
        );
        assert!(
            serde_json::from_value::<ProjectPatch>(json!({"id": "hijack"})).is_err(),
            "patch must reject id mutation"
        );

        assert!(
            store
                .patch_project(
                    "alpha",
                    ProjectPatch {
                        max_attempts: Some(0),
                        ..Default::default()
                    },
                    true,
                    Actor::Human,
                )
                .is_err()
        );
        assert!(
            store
                .patch_project(
                    "alpha",
                    ProjectPatch {
                        max_attempts: Some(11),
                        ..Default::default()
                    },
                    true,
                    Actor::Human,
                )
                .is_err()
        );
        assert!(
            store
                .patch_project(
                    "alpha",
                    ProjectPatch {
                        max_attempts: Some(10),
                        ..Default::default()
                    },
                    true,
                    Actor::Agent,
                )
                .is_err(),
            "agents must not raise max_attempts"
        );
        assert!(
            store
                .patch_project(
                    "alpha",
                    ProjectPatch {
                        max_attempts: Some(2),
                        ..Default::default()
                    },
                    true,
                    Actor::Agent,
                )
                .is_ok(),
            "agents may tighten max_attempts"
        );
        for (bad_name, bad_path, bad_target) in [
            ("api", "api", "--evil"),
            ("-rf", "api", "main"),
            ("api", "/etc", "main"),
            ("api", "../../../../etc", "main"),
            ("api", "~/secret", "main"),
        ] {
            assert!(
                store
                    .patch_project(
                        "alpha",
                        ProjectPatch {
                            repos: Some(vec![RepoSpec {
                                name: bad_name.into(),
                                path: bad_path.into(),
                                target: bad_target.into(),
                                forge: ForgeKind::Github,
                                merge: MergeStrategy::Squash,
                                after: vec![],
                            }]),
                            ..Default::default()
                        },
                        true,
                        Actor::Human,
                    )
                    .is_err(),
                "expected rejection for repo ({bad_name:?}, {bad_path:?}, {bad_target:?})"
            );
        }

        let dry_manifest = store
            .patch_project(
                "alpha",
                ProjectPatch {
                    name: Some("Alpha Renamed".into()),
                    max_attempts: Some(5),
                    state_repo: Some(Some("git@github.com:org/state.git".into())),
                    ..Default::default()
                },
                true,
                Actor::Human,
            )
            .unwrap();
        assert_eq!(dry_manifest.name, "Alpha Renamed");
        assert_eq!(dry_manifest.max_attempts, 5);
        assert_eq!(load_manifest(&ws_a).unwrap().name, "Alpha");

        let saved = store
            .patch_project(
                "alpha",
                ProjectPatch {
                    name: Some("Alpha Renamed".into()),
                    max_attempts: Some(5),
                    state_repo: Some(Some("git@github.com:org/state.git".into())),
                    ..Default::default()
                },
                false,
                Actor::Human,
            )
            .unwrap();
        assert_eq!(saved.id, "alpha");
        assert_eq!(saved.max_attempts, 5);
        assert_eq!(
            saved.state_repo.as_deref(),
            Some("git@github.com:org/state.git")
        );

        let clear_patch: ProjectPatch =
            serde_json::from_value(json!({"state_repo": null})).unwrap();
        let cleared = store
            .patch_project("alpha", clear_patch, false, Actor::Human)
            .unwrap();
        assert!(cleared.state_repo.is_none());

        let mut profiles = HashMap::new();
        profiles.insert(
            "secret-profile".into(),
            machine::AuthProfile {
                env: HashMap::from([("API_TOKEN".into(), "TOP_SECRET_12345".into())]),
            },
        );
        store
            .save_machine(MachineConfig {
                machine_id: "pc-local".into(),
                profiles,
                ..Default::default()
            })
            .unwrap();
        store
            .create_card("alpha", Some("A-1"), "Alpha task", None, vec![], None)
            .unwrap();
        store
            .create_card("beta-secret", Some("B-1"), "Beta task", None, vec![], None)
            .unwrap();

        let ctx = store.workspace_context_json("alpha").unwrap();
        let ctx_text = ctx.to_string();
        assert_eq!(ctx["manifest"]["id"], "alpha");
        assert_eq!(ctx["cards"].as_array().unwrap().len(), 1);
        assert!(!ctx_text.contains("Beta Secret"));
        assert!(!ctx_text.contains("B-1"));
        assert!(!ctx_text.contains("TOP_SECRET_12345"));
        assert!(ctx["machine"].get("profiles").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn actor_guardrails_circuit_breaker_revalidate_resume_and_all_needs() {
        let root = temp_dir("guardrails");
        let ws_dir = root.join("acme");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .init_and_register(&ws_dir, "multi-repo-pr", Some("Acme"), Some("Company"))
            .unwrap();

        assert_eq!(Actor::parse("human").unwrap(), Actor::Human);
        assert_eq!(Actor::parse("Agent").unwrap(), Actor::Agent);
        assert_eq!(Actor::from_opt(None).unwrap(), Actor::Human);
        assert!(Actor::parse("bot").is_err());

        let card = store
            .create_card(
                "acme",
                Some("AC-1"),
                "Enforce gate guardrails",
                Some("lead_merge"),
                vec!["api".into()],
                None,
            )
            .unwrap();
        assert_eq!(card.col, "lead_merge");

        let err_approve = store
            .approve_card_with_hook("acme", "AC-1", HashMap::new(), Actor::Agent, false)
            .unwrap_err();
        assert_eq!(
            err_approve,
            "human gate requires human approval; agents cannot self-approve"
        );

        let err_bypass = store
            .move_card_as("acme", "AC-1", "done", Actor::Agent)
            .unwrap_err();
        assert_eq!(
            err_bypass,
            "agents cannot bypass a human gate directly into done"
        );

        store
            .move_card_as("acme", "AC-1", "build", Actor::Agent)
            .unwrap();
        let err_skip = store
            .move_card_as("acme", "AC-1", "done", Actor::Agent)
            .unwrap_err();
        assert_eq!(
            err_skip,
            "agents cannot bypass a human gate directly into done"
        );

        let mut cheat_col = card.clone();
        cheat_col.col = "done".into();
        assert!(store.save_card("acme", &cheat_col).is_err());

        let orig_cols = load_board(&ws_dir).unwrap().columns;
        let mut retype_gate = orig_cols.clone();
        retype_gate
            .iter_mut()
            .find(|c| c.id == "lead_merge")
            .unwrap()
            .kind = ColumnKind::Active;
        assert!(
            store
                .save_columns_checked("acme", retype_gate, false, Actor::Agent)
                .is_err()
        );
        let drop_gate: Vec<ColumnDef> = orig_cols
            .iter()
            .filter(|c| c.id != "lead_merge")
            .cloned()
            .collect();
        assert!(
            store
                .save_columns_checked("acme", drop_gate, false, Actor::Agent)
                .is_err()
        );
        let mut change_approve = orig_cols.clone();
        change_approve
            .iter_mut()
            .find(|c| c.id == "po_gate")
            .unwrap()
            .approve_to = Some("done".into());
        assert!(
            store
                .save_columns_checked("acme", change_approve, false, Actor::Agent)
                .is_err()
        );
        let mut add_active = orig_cols.clone();
        add_active.insert(3, col_def("lint", "Lint", ColumnKind::Active));
        assert!(
            store
                .save_columns_checked("acme", add_active, true, Actor::Agent)
                .is_ok()
        );

        store
            .move_card_as("acme", "AC-1", "lead_merge", Actor::Agent)
            .unwrap();

        let b1 = store
            .bounce_card("acme", "AC-1", Some("First fix"))
            .unwrap();
        assert_eq!(b1.attempt_epoch, 2);
        assert!(b1.hold_reason.is_none());
        assert!(b1.stale_evidence);

        let mut with_ev = b1;
        with_ev.evidence = vec![EvidenceBadge {
            text: "tests".into(),
            ok: false,
        }];
        store.save_card("acme", &with_ev).unwrap();
        store
            .move_card_as("acme", "AC-1", "lead_merge", Actor::Agent)
            .unwrap();

        let b2 = store
            .bounce_card("acme", "AC-1", Some("Second fix"))
            .unwrap();
        assert_eq!(b2.attempt_epoch, 3);
        let hold = b2.hold_reason.as_deref().unwrap();
        assert!(
            hold.contains("Loop limit reached (3 attempts)"),
            "got: {hold}"
        );
        assert!(
            b2.steps
                .iter()
                .any(|s| s.name == "Circuit breaker" && s.status == "hold")
        );

        let mut cheat_hold = b2.clone();
        cheat_hold.hold_reason = None;
        assert!(store.save_card("acme", &cheat_hold).is_err());
        let mut cheat_stale = b2.clone();
        cheat_stale.stale_evidence = false;
        assert!(store.save_card("acme", &cheat_stale).is_err());
        let mut cheat_epoch = b2.clone();
        cheat_epoch.attempt_epoch = 1;
        assert!(store.save_card("acme", &cheat_epoch).is_err());

        let view = store.view_json();
        let needs = view["all_needs"].as_array().unwrap();
        assert_eq!(needs.len(), 1);
        assert_eq!(needs[0]["workspace_id"], "acme");
        assert_eq!(needs[0]["workspace_name"], "Acme");
        assert_eq!(needs[0]["workspace_group"], "Company");
        assert_eq!(needs[0]["card_id"], "AC-1");
        assert_eq!(needs[0]["needs_kind"], "fix");
        assert_eq!(needs[0]["attempt_epoch"], 3);
        assert_eq!(needs[0]["checks_ok"], 0);
        assert_eq!(needs[0]["checks_total"], 1);

        assert!(
            store
                .revalidate_card_opt("acme", "AC-1", None, None, Some("Bare bypass"))
                .is_err()
        );
        assert!(
            store
                .revalidate_card_opt("acme", "AC-1", Some("not-a-sha!"), None, None)
                .is_err()
        );
        assert!(
            store
                .revalidate_card_opt(
                    "acme",
                    "AC-1",
                    None,
                    Some(vec![EvidenceBadge {
                        text: "broken".into(),
                        ok: false,
                    }]),
                    None,
                )
                .is_err()
        );

        let reval = store
            .revalidate_card_opt(
                "acme",
                "AC-1",
                Some("deadbeef"),
                None,
                Some("All green now"),
            )
            .unwrap();
        assert!(!reval.stale_evidence);
        assert_eq!(reval.head_sha.as_deref(), Some("deadbeef"));
        assert!(reval.evidence[0].ok);
        assert!(
            reval
                .steps
                .iter()
                .any(|s| s.name == "Checks re-verified" && s.summary == "All green now")
        );

        assert!(store.resume_card("acme", "AC-1", Actor::Agent).is_err());
        let resumed = store.resume_card("acme", "AC-1", Actor::Human).unwrap();
        assert!(resumed.hold_reason.is_none());
        assert!(resumed.steps.iter().any(|s| s.name == "Resumed"));

        store
            .move_card_as("acme", "AC-1", "lead_merge", Actor::Agent)
            .unwrap();
        let (approved, _) = store
            .approve_card_with_hook("acme", "AC-1", HashMap::new(), Actor::Human, false)
            .unwrap();
        assert_eq!(approved.col, "done");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prepare_run_agent_worktree_diff_last_writer_and_link_terminal() {
        let root = temp_dir("run-agent");
        let git_ws = root.join("git-ws");
        init_git_repo(&git_ws, "main", Some("git@github.com:alice/git-ws.git"));
        std::fs::write(git_ws.join("README.md"), "hello\n").unwrap();
        run_git_test(&git_ws, &["add", "."]);
        run_git_test(&git_ws, &["commit", "-m", "init"]);

        let trunk_ws = root.join("trunk-ws");
        std::fs::create_dir_all(&trunk_ws).unwrap();

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .save_machine(MachineConfig {
                machine_id: "local-mac".into(),
                hc_name: "local-mac".into(),
                ..Default::default()
            })
            .unwrap();
        store
            .init_and_register(&git_ws, "multi-repo-pr", Some("GitWS"), Some("Personal"))
            .unwrap();
        store
            .init_and_register(&trunk_ws, "shared-trunk", Some("TrunkWS"), Some("Personal"))
            .unwrap();

        store
            .create_card(
                "gitws",
                Some("G-1"),
                "Implement auth middleware",
                None,
                vec!["api".into()],
                Some("Verify JWT signatures"),
            )
            .unwrap();

        assert!(
            store
                .prepare_run_agent("gitws", "G-1", "unknown-bot", None)
                .is_err()
        );

        assert_eq!(
            std::fs::read_to_string(git_ws.join(".flightdeck/.gitignore")).unwrap(),
            "worktrees/\n"
        );

        let (card, plan) = store
            .prepare_run_agent("gitws", "G-1", "Claude Code", None)
            .unwrap();
        assert_eq!(
            card.col, "todo",
            "must not skip po_gate between todo and build"
        );
        assert_eq!(card.owner_machine.as_deref(), Some("local-mac"));
        assert_eq!(card.last_writer_model.as_deref(), Some("Claude Code"));
        assert_eq!(plan.argv, vec!["claude"]);
        assert_eq!(plan.machine, "local-mac");
        assert_eq!(plan.branch.as_deref(), Some("fd/g-1"));
        assert!(
            plan.worktree
                .as_deref()
                .unwrap()
                .ends_with(".flightdeck/worktrees/G-1")
        );
        assert!(Path::new(&plan.folder).join(".git").exists());
        assert!(plan.prompt.contains("G-1"));
        assert!(plan.prompt.contains("Implement auth middleware"));
        assert!(plan.prompt.contains("Verify JWT signatures"));
        assert!(plan.prompt.contains("flightdeck board context gitws"));
        assert!(plan.prompt.contains("flightdeck board report gitws G-1"));
        assert!(!plan.prompt.contains("--workspace"));
        assert!(card.steps.iter().any(|s| s.name == "Agent started"));
        assert_eq!(card.tracks.len(), 1);
        assert_eq!(card.tracks[0].worktree, plan.folder);

        let git_add_out = std::process::Command::new("git")
            .arg("-C")
            .arg(&git_ws)
            .args(["add", "-A"])
            .output()
            .unwrap();
        assert!(git_add_out.status.success());
        let stderr = String::from_utf8_lossy(&git_add_out.stderr);
        assert!(
            !stderr.contains("embedded git repository"),
            "worktrees must be ignored by .flightdeck/.gitignore: {stderr}"
        );
        let staged = std::process::Command::new("git")
            .arg("-C")
            .arg(&git_ws)
            .args(["diff", "--cached", "--name-only"])
            .output()
            .unwrap();
        let staged_list = String::from_utf8_lossy(&staged.stdout);
        assert!(
            !staged_list.contains(".flightdeck/"),
            "staged: {staged_list}"
        );
        assert!(!staged_list.contains("worktrees/"), "staged: {staged_list}");

        let linked = store
            .link_terminal("gitws", "G-1", "term://herdr/pane-7", None)
            .unwrap();
        assert_eq!(
            linked.tracks[0].terminal.as_deref(),
            Some("term://herdr/pane-7")
        );

        let linked_new = store
            .link_terminal("gitws", "G-1", "term://herdr/pane-8", Some("web"))
            .unwrap();
        assert_eq!(linked_new.tracks.len(), 2);
        assert_eq!(
            linked_new.tracks[1].terminal.as_deref(),
            Some("term://herdr/pane-8")
        );

        store
            .move_card_as("gitws", "G-1", "review", Actor::Human)
            .unwrap();
        let same_model_err = store
            .prepare_run_agent("gitws", "G-1", "claude", None)
            .unwrap_err();
        assert!(
            same_model_err.contains("different model"),
            "expected diff_last_writer rejection, got: {same_model_err}"
        );

        let (reviewed, review_plan) = store
            .prepare_run_agent("gitws", "G-1", "codex", None)
            .unwrap();
        assert_eq!(reviewed.last_writer_model.as_deref(), Some("Codex"));
        assert_eq!(review_plan.argv, vec!["codex"]);
        assert_eq!(review_plan.folder, plan.folder);
        assert!(review_plan.prompt.contains("Cross-model review"));

        let (_remote_card, remote_plan) = store
            .prepare_run_agent("gitws", "G-1", "agy", Some("remote-mac"))
            .unwrap();
        assert_eq!(remote_plan.argv, vec!["agy"]);
        assert!(!remote_plan.skip_permissions);
        assert_eq!(remote_plan.machine, "remote-mac");
        assert!(remote_plan.worktree.is_none());

        store
            .create_card("trunkws", Some("S-1"), "Fix checkout", None, vec![], None)
            .unwrap();
        let (trunk_card, trunk_plan) = store
            .prepare_run_agent("trunkws", "S-1", "claude", None)
            .unwrap();
        assert_eq!(trunk_card.col, "swarm");
        assert!(trunk_plan.worktree.is_none());
        assert_eq!(
            PathBuf::from(&trunk_plan.folder),
            std::fs::canonicalize(&trunk_ws).unwrap()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn create_cards_batch_and_monotonic_next_card_id() {
        let root = temp_dir("batch");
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
        let manifest = store
            .patch_project(
                "shop",
                ProjectPatch {
                    id_prefix: Some(Some("BL".into())),
                    ..Default::default()
                },
                false,
                Actor::Human,
            )
            .unwrap();

        std::fs::write(ws_dir.join(".flightdeck/tasks/BL-9.json"), "{not-json}").unwrap();
        assert_eq!(next_card_id(&ws_dir, &manifest, &[]), "BL-10");

        assert!(store.create_cards_batch("shop", vec![]).is_err());
        let too_many: Vec<BatchCardInput> = (0..26)
            .map(|i| BatchCardInput {
                title: format!("Task {i}"),
                ..Default::default()
            })
            .collect();
        assert!(store.create_cards_batch("shop", too_many).is_err());

        let bad_atomic = vec![
            BatchCardInput {
                title: "Valid first".into(),
                ..Default::default()
            },
            BatchCardInput {
                title: "   ".into(),
                ..Default::default()
            },
        ];
        assert!(store.create_cards_batch("shop", bad_atomic).is_err());
        assert!(load_cards(&ws_dir).is_empty());

        let str_brief_item: BatchCardInput = serde_json::from_value(json!({
            "title": "Class: unified toast errors",
            "scopes": ["web"],
            "needs": ["BL-10"],
            "brief": "Line A\nLine B",
            "priority": 1,
            "external_ref": "gh:acme/shop#401"
        }))
        .unwrap();

        let created = store
            .create_cards_batch(
                "shop",
                vec![
                    BatchCardInput {
                        title: "Fix login retry".into(),
                        scopes: vec!["api".into(), "web".into()],
                        brief: vec!["Retry 3x".into()],
                        ..Default::default()
                    },
                    str_brief_item,
                ],
            )
            .unwrap();
        assert_eq!(created.len(), 2);
        assert_eq!(created[0].id, "BL-10");
        assert_eq!(created[0].col, "ready");
        assert_eq!(created[1].id, "BL-11");
        assert_eq!(created[1].priority, 1);
        assert_eq!(created[1].needs, vec!["BL-10"]);
        assert_eq!(created[1].brief, vec!["Line A", "Line B"]);
        assert_eq!(created[1].external_ref.as_deref(), Some("gh:acme/shop#401"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn report_worker_result_advances_active_never_bypasses_gate_and_bounces_with_breaker() {
        let root = temp_dir("worker-result");
        let ws_dir = root.join("acme");
        std::fs::create_dir_all(&ws_dir).unwrap();

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .init_and_register(&ws_dir, "multi-repo-pr", Some("Acme"), Some("Company"))
            .unwrap();
        store
            .create_card(
                "acme",
                Some("W-1"),
                "Worker lifecycle",
                Some("build"),
                vec!["api".into()],
                None,
            )
            .unwrap();

        assert!(
            store
                .report_worker_result(
                    "acme",
                    "W-1",
                    WorkerReport {
                        verdict: "maybe".into(),
                        ..Default::default()
                    },
                )
                .is_err()
        );
        assert!(
            store
                .report_worker_result(
                    "acme",
                    "W-1",
                    WorkerReport {
                        verdict: "pass".into(),
                        head_sha: Some("not-hex!".into()),
                        ..Default::default()
                    },
                )
                .is_err()
        );

        let moved_review = store
            .report_worker_result(
                "acme",
                "W-1",
                WorkerReport {
                    verdict: "pass".into(),
                    summary: Some("Build complete".into()),
                    head_sha: Some("1234abcd".into()),
                    evidence: Some(vec![EvidenceBadge {
                        text: "cargo test 40/40".into(),
                        ok: true,
                    }]),
                    summary_changed: Some("Added retry logic".into()),
                    summary_verified: Some("All 40 unit tests pass".into()),
                    summary_risk: Some("Low risk".into()),
                },
            )
            .unwrap();
        assert_eq!(moved_review.col, "review");
        assert!(!moved_review.stale_evidence);
        assert!(moved_review.last_activity_ms.is_some());
        assert_eq!(
            moved_review.summary_changed.as_deref(),
            Some("Added retry logic")
        );
        assert_eq!(
            moved_review.summary_verified.as_deref(),
            Some("All 40 unit tests pass")
        );
        assert_eq!(moved_review.summary_risk.as_deref(), Some("Low risk"));

        let moved_gate = store
            .report_worker_result(
                "acme",
                "W-1",
                WorkerReport {
                    verdict: "pass".into(),
                    summary: Some("Cross-review passed".into()),
                    head_sha: Some("1234abcd".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(moved_gate.col, "lead_merge");

        let stayed_gate = store
            .report_worker_result(
                "acme",
                "W-1",
                WorkerReport {
                    verdict: "pass".into(),
                    summary: Some("Extra check in gate".into()),
                    head_sha: Some("1234abcd".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            stayed_gate.col, "lead_merge",
            "worker pass must never self-approve a human gate into done"
        );
        assert!(
            stayed_gate
                .steps
                .iter()
                .any(|s| s.name == "Worker verified")
        );

        let f1 = store
            .report_worker_result(
                "acme",
                "W-1",
                WorkerReport {
                    verdict: "fail".into(),
                    summary: Some("Missing edge case".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(f1.col, "build");
        assert_eq!(f1.attempt_epoch, 2);
        assert!(f1.stale_evidence);
        assert!(f1.hold_reason.is_none());

        let still_stale = store
            .report_worker_result(
                "acme",
                "W-1",
                WorkerReport {
                    verdict: "pass".into(),
                    summary: Some("No proof attached".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(still_stale.stale_evidence);

        let f2 = store
            .report_worker_result(
                "acme",
                "W-1",
                WorkerReport {
                    verdict: "fail".into(),
                    summary: Some("Still broken".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(f2.attempt_epoch, 3);
        assert!(
            f2.hold_reason
                .as_deref()
                .is_some_and(|h| h.contains("Loop limit reached"))
        );

        let held_pass = store.report_worker_result(
            "acme",
            "W-1",
            WorkerReport {
                verdict: "pass".into(),
                summary: Some("Trying to bypass hold".into()),
                head_sha: Some("deadbeef".into()),
                ..Default::default()
            },
        );
        assert!(held_pass.is_err());
        let held_fail = store.report_worker_result(
            "acme",
            "W-1",
            WorkerReport {
                verdict: "fail".into(),
                summary: Some("Extra fail on held card".into()),
                ..Default::default()
            },
        );
        assert!(held_fail.is_err());
        let still_held = load_card_with_path(&ws_dir, "W-1").unwrap().0;
        assert_eq!(still_held.col, "build");
        assert_eq!(still_held.attempt_epoch, 3);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn v04_actor_guardrails_gate_hooks_and_commit_trunk_hook() {
        let root = temp_dir("v04-guardrails");
        let ws_dir = root.join("trunk");
        init_git_repo(&ws_dir, "master", None);
        std::fs::write(ws_dir.join("leased.txt"), "v1\n").unwrap();
        std::fs::write(ws_dir.join("other.txt"), "v1\n").unwrap();
        run_git_test(&ws_dir, &["add", "."]);
        run_git_test(&ws_dir, &["commit", "-m", "init"]);

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .init_and_register(&ws_dir, "shared-trunk", Some("Trunk"), Some("Personal"))
            .unwrap();

        let orig_cols = load_board(&ws_dir).unwrap().columns;
        let mut agent_hook_change = orig_cols.clone();
        agent_hook_change
            .iter_mut()
            .find(|c| c.id == "commit_gate")
            .unwrap()
            .gate_hook = GateHook::CommitTrunk;
        assert!(
            store
                .save_columns_checked("trunk", agent_hook_change.clone(), false, Actor::Agent)
                .is_err()
        );

        let mut agent_active_hook = orig_cols.clone();
        agent_active_hook
            .iter_mut()
            .find(|c| c.id == "swarm")
            .unwrap()
            .gate_hook = GateHook::GhCloseIssue;
        assert!(
            store
                .save_columns_checked("trunk", agent_active_hook.clone(), false, Actor::Agent)
                .is_err()
        );
        assert!(
            store
                .save_columns_checked("trunk", agent_active_hook, false, Actor::Human)
                .is_err()
        );

        let mut agent_new_col_hook = orig_cols.clone();
        let mut sneak = col_def("sneak", "Sneak", ColumnKind::Active);
        sneak.gate_hook = GateHook::GhMerge;
        agent_new_col_hook.insert(1, sneak);
        assert!(
            store
                .save_columns_checked("trunk", agent_new_col_hook, false, Actor::Agent)
                .is_err()
        );

        store
            .save_columns_checked("trunk", agent_hook_change, false, Actor::Human)
            .unwrap();

        assert!(
            store
                .patch_project(
                    "trunk",
                    ProjectPatch {
                        autopilot: Some(true),
                        ..Default::default()
                    },
                    false,
                    Actor::Agent,
                )
                .is_err()
        );
        assert!(
            store
                .patch_project(
                    "trunk",
                    ProjectPatch {
                        gh_repo: Some(Some("evil/repo".into())),
                        ..Default::default()
                    },
                    false,
                    Actor::Agent,
                )
                .is_err()
        );
        assert!(
            store
                .patch_project(
                    "trunk",
                    ProjectPatch {
                        autopilot_timeout_mins: Some(4),
                        ..Default::default()
                    },
                    true,
                    Actor::Human,
                )
                .is_err()
        );
        assert!(
            store
                .patch_project(
                    "trunk",
                    ProjectPatch {
                        autopilot_timeout_mins: Some(241),
                        ..Default::default()
                    },
                    true,
                    Actor::Human,
                )
                .is_err()
        );
        assert!(
            store
                .patch_project(
                    "trunk",
                    ProjectPatch {
                        gh_repo: Some(Some("-evil/repo".into())),
                        ..Default::default()
                    },
                    true,
                    Actor::Human,
                )
                .is_err()
        );
        assert!(
            store
                .patch_project(
                    "trunk",
                    ProjectPatch {
                        id_prefix: Some(Some("9BAD".into())),
                        ..Default::default()
                    },
                    true,
                    Actor::Human,
                )
                .is_err()
        );

        let patched = store
            .patch_project(
                "trunk",
                ProjectPatch {
                    autopilot: Some(true),
                    autopilot_tool: Some("codex".into()),
                    autopilot_review_tool: Some("claude".into()),
                    autopilot_timeout_mins: Some(30),
                    gh_repo: Some(Some("acme/shopms".into())),
                    gh_label: Some(Some("board:f249".into())),
                    id_prefix: Some(Some("BL".into())),
                    ..Default::default()
                },
                false,
                Actor::Human,
            )
            .unwrap();
        assert!(patched.autopilot);
        assert_eq!(patched.autopilot_tool, "codex");
        assert_eq!(patched.autopilot_review_tool, "claude");
        assert_eq!(patched.autopilot_timeout_mins, 30);
        assert_eq!(patched.gh_repo.as_deref(), Some("acme/shopms"));
        assert_eq!(patched.gh_label.as_deref(), Some("board:f249"));
        assert_eq!(patched.id_prefix.as_deref(), Some("BL"));

        store
            .create_card(
                "trunk",
                Some("BL-1"),
                "Scoped trunk change",
                Some("commit_gate"),
                vec!["leased.txt".into()],
                None,
            )
            .unwrap();

        let hook_fail =
            store.approve_card_with_hook("trunk", "BL-1", HashMap::new(), Actor::Human, true);
        assert!(hook_fail.is_err());
        assert_eq!(
            load_card_with_path(&ws_dir, "BL-1").unwrap().0.col,
            "commit_gate",
            "failed hook must not advance card"
        );

        std::fs::write(ws_dir.join("leased.txt"), "v2\n").unwrap();
        std::fs::write(ws_dir.join("other.txt"), "unrelated-dirty\n").unwrap();

        let (approved, hook_res) = store
            .approve_card_with_hook("trunk", "BL-1", HashMap::new(), Actor::Human, true)
            .unwrap();
        assert_eq!(approved.col, "closed");
        let hr = hook_res.expect("hook result");
        assert_eq!(hr.hook, GateHook::CommitTrunk);
        assert!(hr.ok);
        assert_eq!(approved.head_sha.as_deref(), Some(hr.detail.as_str()));
        assert!(approved.steps.iter().any(|s| s.name == "Gate hook"));

        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&ws_dir)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        let status_txt = String::from_utf8_lossy(&status.stdout);
        assert!(status_txt.contains("M other.txt"), "got: {status_txt}");
        assert!(!status_txt.contains("leased.txt"), "got: {status_txt}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_screenshot_asset_rejects_traversal_and_stages_valid_images() {
        static HERDR_ENV_LOCK: Mutex<()> = Mutex::new(());
        struct EnvGuard(Option<String>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: guarded by `HERDR_ENV_LOCK` for the lifetime of this test.
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("HERDR_APP_HOME", v),
                        None => std::env::remove_var("HERDR_APP_HOME"),
                    }
                }
            }
        }

        let _lock = HERDR_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = temp_dir("shots");
        let ws_dir = root.join("ws");
        let outside_dir = root.join("outside");
        let herdr_home = root.join("herdr-home");
        std::fs::create_dir_all(ws_dir.join(".flightdeck/evidence")).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let prev = std::env::var("HERDR_APP_HOME").ok();
        let _guard = EnvGuard(prev);
        // SAFETY: guarded by `HERDR_ENV_LOCK` and restored by `EnvGuard`.
        unsafe {
            std::env::set_var("HERDR_APP_HOME", &herdr_home);
        }

        let valid_png = ws_dir.join(".flightdeck/evidence/modal.png");
        std::fs::write(&valid_png, [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]).unwrap();
        let fake_png = ws_dir.join(".flightdeck/evidence/fake.png");
        std::fs::write(&fake_png, b"SECRET=1\n").unwrap();
        let dot_env = ws_dir.join(".env");
        std::fs::write(&dot_env, [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]).unwrap();
        let secret_png = outside_dir.join("secret.png");
        std::fs::write(
            &secret_png,
            [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
        )
        .unwrap();
        let bad_ext = ws_dir.join(".flightdeck/evidence/script.svg");
        std::fs::write(&bad_ext, "<svg/>").unwrap();

        #[cfg(unix)]
        {
            let _ = std::os::unix::fs::symlink(
                &secret_png,
                ws_dir.join(".flightdeck/evidence/escape.png"),
            );
            let _ =
                std::os::unix::fs::symlink(&dot_env, ws_dir.join(".flightdeck/evidence/env.png"));
        }

        assert!(
            stage_screenshot_asset(&ws_dir, ".flightdeck/evidence/modal.png").is_none(),
            "skip staging when mods/flightdeck directory is absent"
        );

        std::fs::create_dir_all(herdr_home.join("mods/flightdeck")).unwrap();

        assert!(stage_screenshot_asset(&ws_dir, "../outside/secret.png").is_none());
        assert!(stage_screenshot_asset(&ws_dir, &secret_png.to_string_lossy()).is_none());
        assert!(stage_screenshot_asset(&ws_dir, ".flightdeck/evidence/script.svg").is_none());
        assert!(stage_screenshot_asset(&ws_dir, ".flightdeck/evidence/fake.png").is_none());
        #[cfg(unix)]
        {
            assert!(stage_screenshot_asset(&ws_dir, ".flightdeck/evidence/escape.png").is_none());
            assert!(stage_screenshot_asset(&ws_dir, ".flightdeck/evidence/env.png").is_none());
        }

        let asset = stage_screenshot_asset(&ws_dir, ".flightdeck/evidence/modal.png")
            .expect("valid png staged");
        assert!(asset.starts_with("mods/flightdeck/_shots/"));
        assert!(asset.ends_with(".png"));
        assert!(herdr_home.join(&asset).is_file());

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .init_and_register(&ws_dir, "simple", Some("Shots"), None)
            .unwrap();
        let mut card = store
            .create_card("shots", Some("S-1"), "Visual proof", None, vec![], None)
            .unwrap();
        card.screenshots.push(ScreenshotRef {
            label: "Modal".into(),
            path: ".flightdeck/evidence/modal.png".into(),
            caption: "Look".into(),
        });
        store.save_card("shots", &card).unwrap();

        let view = store.view_json();
        let shot_json = &view["workspaces"][0]["cards"][0]["screenshots"][0];
        assert_eq!(shot_json["asset"], asset);

        let demo_specs = demo_workspace_specs();
        let acme = demo_specs.iter().find(|s| s.id == "acme-core").unwrap();
        let lead_merge = acme
            .board
            .columns
            .iter()
            .find(|c| c.id == "lead_merge")
            .unwrap();
        assert_eq!(lead_merge.gate_hook, GateHook::GhMergeSquash);
        let acme_08 = acme.cards.iter().find(|c| c.id == "ACME-08").unwrap();
        assert!(acme_08.summary_changed.is_some());
        assert!(acme_08.summary_verified.is_some());
        assert!(acme_08.summary_risk.is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn export_workspace_json_preserves_full_cards_and_omits_secrets() {
        let root = temp_dir("export-full");
        let ws_dir = root.join("shopms");
        std::fs::create_dir_all(&ws_dir).unwrap();
        init_git_repo(
            &ws_dir,
            "main",
            Some("git@github.com:ThanhNhonCNTT/ShopMS.git"),
        );
        std::fs::write(ws_dir.join("README.md"), "# shopms\n").unwrap();
        run_git_test(&ws_dir, &["add", "README.md"]);
        run_git_test(&ws_dir, &["commit", "-m", "init"]);

        let mut profiles = HashMap::new();
        profiles.insert(
            "corp".into(),
            machine::AuthProfile {
                env: HashMap::from([("GH_TOKEN".into(), "ghp_export_secret_token".into())]),
            },
        );
        let machine_cfg = MachineConfig {
            machine_id: "mac-studio".into(),
            hc_name: "mac-studio".into(),
            profiles,
            ..Default::default()
        };
        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store.save_machine(machine_cfg).unwrap();

        let mut manifest = store
            .init_and_register(&ws_dir, "multi-repo-pr", Some("ShopMS"), Some("Personal"))
            .unwrap();
        assert_eq!(
            manifest.project_key.as_deref(),
            Some("github.com/thanhnhoncntt/shopms")
        );
        manifest.profile = Some("corp".into());
        write_typed_json(&ws_dir.join(".flightdeck/project.json"), &manifest).unwrap();

        let mut card = store
            .create_card(
                "shopms",
                Some("FD-1"),
                "Unify checkout pipeline",
                Some("lead_merge"),
                vec!["api".into(), "web".into()],
                Some("Line one\nLine two"),
            )
            .unwrap();
        card.evidence = vec![
            EvidenceBadge {
                text: "cargo test 54/54".into(),
                ok: true,
            },
            EvidenceBadge {
                text: "e2e smoke".into(),
                ok: false,
            },
        ];
        card.decisions = vec![DecisionGate {
            id: "D-1".into(),
            title: "Retry window".into(),
            options: vec![DecisionOption {
                title: "Exponential".into(),
                desc: "5m cap".into(),
            }],
            picked: None,
        }];
        card.tracks = vec![ExecTrack {
            label: "shopms".into(),
            status: "review".into(),
            repo: "shopms".into(),
            branch: "fd/fd-1".into(),
            worktree: ".flightdeck/worktrees/FD-1".into(),
            merge: Some(MergeStrategy::Squash),
            pr: Some("#42".into()),
            after: vec![],
            terminal: Some("term-1".into()),
        }];
        card.screenshots = vec![ScreenshotRef {
            label: "Checkout".into(),
            path: ".flightdeck/evidence/checkout.png".into(),
            caption: "Verified".into(),
        }];
        card.steps = vec![CardStep {
            name: "Build".into(),
            status: "ok".into(),
            summary: "Compiled cleanly".into(),
            dur: "2m".into(),
            log: "All checks green".into(),
        }];
        card.summary_changed = Some("Unified checkout handler".into());
        card.summary_verified = Some("54 tests green".into());
        card.summary_risk = Some("Low".into());
        write_card(&ws_dir, &card).unwrap();

        let exported = store.export_workspace_json("shopms").unwrap();
        let serialized = exported.to_string();
        assert!(!serialized.contains("ghp_export_secret_token"));
        assert!(exported["manifest"].get("profile").is_none());
        assert!(exported["machine"].get("profiles").is_none());
        assert_eq!(exported["project_key"], "github.com/thanhnhoncntt/shopms");
        assert_eq!(
            exported["manifest"]["project_key"],
            "github.com/thanhnhoncntt/shopms"
        );
        assert_eq!(exported["repos"][0]["current_branch"], "main");
        assert!(exported["repos"][0]["head_sha"].as_str().is_some());

        let c = &exported["cards"][0];
        assert_eq!(c["id"], "FD-1");
        assert_eq!(c["body"], "Line one\nLine two");
        assert_eq!(c["brief"].as_array().unwrap().len(), 2);
        assert_eq!(c["steps"][0]["summary"], "Compiled cleanly");
        assert_eq!(c["decisions"][0]["title"], "Retry window");
        assert_eq!(c["evidence"][0]["text"], "cargo test 54/54");
        assert_eq!(c["tracks"][0]["pr"], "#42");
        assert_eq!(c["screenshots"][0]["label"], "Checkout");
        assert_eq!(c["summary_changed"], "Unified checkout handler");
        assert_eq!(c["summary_verified"], "54 tests green");
        assert_eq!(c["summary_risk"], "Low");
        assert_eq!(c["checks_ok"], 1);
        assert_eq!(c["checks_total"], 2);
        assert_eq!(c["pending_decisions"], 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn view_json_unifies_multi_checkout_and_prepare_run_targets_peer_root() {
        let root = temp_dir("unify-checkouts");
        let osshop_dir = root.join("osshop");
        std::fs::create_dir_all(&osshop_dir).unwrap();
        init_git_repo(
            &osshop_dir,
            "main",
            Some("git@github.com:thanhnhoncntt/shopms.git"),
        );

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .save_machine(MachineConfig {
                machine_id: "mac-pro".into(),
                hc_name: "mac-pro".into(),
                ..Default::default()
            })
            .unwrap();

        let manifest = store
            .init_and_register(&osshop_dir, "simple", Some("osshop"), Some("Personal"))
            .unwrap();
        assert_eq!(
            manifest.project_key.as_deref(),
            Some("github.com/thanhnhoncntt/shopms")
        );

        store
            .register_remote_workspace(
                "nhons-macbook-pro",
                "shopms",
                "/Users/n/Projects/shopms",
                Some("shopms"),
            )
            .unwrap();

        let remote_cards: Vec<Value> = (1..=12)
            .map(|n| {
                json!({
                    "id": format!("FD-{n}"),
                    "title": format!("Remote card #{n}"),
                    "col": if n == 12 { "gate" } else { "todo" },
                    "brief": [format!("Brief for FD-{n}")],
                    "body": format!("Brief for FD-{n}"),
                    "steps": [{"name": "Plan", "status": "ok", "summary": "Done", "dur": "1m", "log": ""}],
                    "evidence": [{"text": "unit ok", "ok": true}],
                    "decisions": [],
                    "tracks": [],
                    "screenshots": [],
                    "attempt_epoch": 1,
                    "stale_evidence": false,
                    "priority": 0
                })
            })
            .collect();

        {
            let mut st = store.state.lock().unwrap();
            st.remote_snapshots.insert(
                "shopms".into(),
                RemoteSnapshot {
                    context: Some(json!({
                        "project_key": "github.com/thanhnhoncntt/shopms",
                        "manifest": {
                            "id": "shopms",
                            "name": "ShopMS",
                            "group": "Personal",
                            "project_key": "github.com/thanhnhoncntt/shopms",
                            "isolation": "shared-trunk",
                            "tracker": "local",
                            "mode_label": "Shared trunk",
                            "scopes": ["api", "web"],
                            "repos": [],
                            "max_attempts": 3,
                            "autopilot": false,
                            "autopilot_tool": "agy",
                            "autopilot_review_tool": "claude",
                            "autopilot_timeout_mins": 25
                        },
                        "columns": [
                            {"id": "todo", "name": "Todo", "kind": "queue"},
                            {"id": "gate", "name": "Gate", "kind": "gate", "approve_label": "Approve"}
                        ],
                        "cards": remote_cards,
                        "overlaps": []
                    })),
                    offline: false,
                },
            );
        }

        let unified = store.view_json();
        let ws_list = unified["workspaces"].as_array().unwrap();
        assert_eq!(
            ws_list.len(),
            1,
            "local osshop and remote shopms must merge into ONE workspace"
        );
        let ws = &ws_list[0];
        assert_eq!(ws["id"], "shopms");
        assert_eq!(ws["name"], "ShopMS");
        assert_eq!(ws["project_key"], "github.com/thanhnhoncntt/shopms");
        assert_eq!(ws["remote_machine"], "nhons-macbook-pro");
        assert_eq!(ws["sync_mode"], "remote-bridge");
        assert_eq!(ws["cards"].as_array().unwrap().len(), 12);
        assert_eq!(ws["cards"][0]["steps"][0]["summary"], "Done");
        assert_eq!(ws["cards"][0]["evidence"][0]["text"], "unit ok");

        let checkouts = ws["checkouts"].as_array().unwrap();
        assert_eq!(checkouts.len(), 2);
        assert_eq!(checkouts[0]["machine"], "mac-pro");
        assert_eq!(checkouts[0]["local"], true);
        assert_eq!(checkouts[0]["ws_id"], "osshop");
        assert_eq!(checkouts[1]["machine"], "nhons-macbook-pro");
        assert_eq!(checkouts[1]["local"], false);
        assert_eq!(checkouts[1]["ws_id"], "shopms");
        assert_eq!(checkouts[1]["online"], true);

        let resolved = store.local_checkout_for_ws("shopms").unwrap();
        assert_eq!(resolved.0, "osshop");
        assert_eq!(resolved.1, std::fs::canonicalize(&osshop_dir).unwrap());

        store
            .patch_project(
                "osshop",
                ProjectPatch {
                    state_repo: Some(Some("git@github.com:thanhnhoncntt/fd-state.git".into())),
                    ..Default::default()
                },
                false,
                Actor::Human,
            )
            .unwrap();
        store
            .create_card(
                "osshop",
                Some("FD-1"),
                "Synced local task",
                None,
                vec![],
                None,
            )
            .unwrap();

        let hybrid = store.view_json();
        let h_list = hybrid["workspaces"].as_array().unwrap();
        assert_eq!(h_list.len(), 1);
        assert_eq!(h_list[0]["id"], "osshop");
        assert_eq!(h_list[0]["sync_mode"], "hybrid");
        assert!(h_list[0]["remote_machine"].is_null());
        assert_eq!(
            h_list[0]["sync_state"]["repo"],
            "git@github.com:thanhnhoncntt/fd-state.git"
        );
        assert_eq!(h_list[0]["checkouts"].as_array().unwrap().len(), 2);

        let (_card, peer_plan) = store
            .prepare_run_agent("osshop", "FD-1", "claude", Some("nhons-macbook-pro"))
            .unwrap();
        assert_eq!(peer_plan.machine, "nhons-macbook-pro");
        assert_eq!(peer_plan.folder, "/Users/n/Projects/shopms");
        assert!(peer_plan.worktree.is_none());
        assert!(!osshop_dir.join(".flightdeck/worktrees/FD-1").exists());

        let exclude_text =
            std::fs::read_to_string(osshop_dir.join(".git/info/exclude")).unwrap_or_default();
        assert!(
            exclude_text.lines().any(|l| l.trim() == ".flightdeck/"),
            "new init_workspace must add .flightdeck/ to .git/info/exclude"
        );

        assert!(
            store
                .patch_project(
                    "osshop",
                    ProjectPatch {
                        sync_enabled: Some(true),
                        ..Default::default()
                    },
                    false,
                    Actor::Agent,
                )
                .is_err()
        );
        assert!(
            store
                .patch_project(
                    "osshop",
                    ProjectPatch {
                        sync_enabled: Some(false),
                        ..Default::default()
                    },
                    false,
                    Actor::Agent,
                )
                .is_err()
        );
        assert!(
            store
                .patch_project(
                    "osshop",
                    ProjectPatch {
                        autopilot_workers: Some(Some(0)),
                        ..Default::default()
                    },
                    false,
                    Actor::Human,
                )
                .is_err()
        );
        assert!(
            store
                .patch_project(
                    "osshop",
                    ProjectPatch {
                        autopilot_workers: Some(Some(4)),
                        autopilot_machine: Some(Some("nhons-macbook-pro".into())),
                        allow_parallel_scopes: Some(true),
                        ..Default::default()
                    },
                    false,
                    Actor::Human,
                )
                .is_ok()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn orchestration_mode_compat_guardrails_terminal_validation_and_inbox_cap() {
        assert_eq!(
            OrchestrationMode::parse("observer").unwrap(),
            OrchestrationMode::Observer
        );
        assert_eq!(
            OrchestrationMode::parse("Coordinator").unwrap(),
            OrchestrationMode::Coordinator
        );
        assert_eq!(
            OrchestrationMode::parse("AUTOPILOT").unwrap(),
            OrchestrationMode::Autopilot
        );
        assert_eq!(OrchestrationMode::Observer.as_str(), "observer");
        assert_eq!(OrchestrationMode::Coordinator.as_str(), "coordinator");
        assert_eq!(OrchestrationMode::Autopilot.as_str(), "autopilot");
        assert!(OrchestrationMode::parse("invalid").is_err());

        assert_eq!(validate_terminal_addr("t112").unwrap(), "t112");
        assert_eq!(
            validate_terminal_addr("nhons-macbook-pro/t112").unwrap(),
            "nhons-macbook-pro/t112"
        );
        assert!(validate_terminal_addr("").is_err());
        assert!(validate_terminal_addr("-evil").is_err());
        assert!(validate_terminal_addr("box/-t1").is_err());
        assert!(validate_terminal_addr("a/b/c").is_err());
        assert!(validate_terminal_addr("t1; rm -rf /").is_err());
        assert!(validate_terminal_addr("../t1").is_err());

        let root = temp_dir("orch-modes");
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

        let mut legacy_manifest = load_manifest(&ws_dir).unwrap();
        assert_eq!(
            effective_orchestration_mode(&legacy_manifest),
            OrchestrationMode::Observer
        );
        legacy_manifest.autopilot = true;
        legacy_manifest.orchestration_mode = None;
        assert_eq!(
            effective_orchestration_mode(&legacy_manifest),
            OrchestrationMode::Autopilot
        );

        assert!(
            store
                .set_orchestration_mode("shop", OrchestrationMode::Coordinator, None, Actor::Agent)
                .is_err()
        );
        assert!(
            store
                .set_orchestration_mode("shop", OrchestrationMode::Observer, None, Actor::Agent)
                .is_err()
        );
        assert!(
            store
                .patch_project(
                    "shop",
                    ProjectPatch {
                        coordinator_terminal: Some(Some("t112".into())),
                        ..Default::default()
                    },
                    false,
                    Actor::Agent,
                )
                .is_err()
        );
        assert!(
            store
                .patch_project(
                    "shop",
                    ProjectPatch {
                        coordinator_tool: Some(Some("codex".into())),
                        ..Default::default()
                    },
                    false,
                    Actor::Agent,
                )
                .is_err()
        );
        assert!(store.set_autopilot("shop", true, Actor::Agent).is_err());

        let m_auto = store.set_autopilot("shop", true, Actor::Human).unwrap();
        assert!(m_auto.autopilot);
        assert_eq!(
            effective_orchestration_mode(&m_auto),
            OrchestrationMode::Autopilot
        );

        assert!(
            store
                .set_orchestration_mode(
                    "shop",
                    OrchestrationMode::Coordinator,
                    Some(Some("-bad-term".into())),
                    Actor::Human,
                )
                .is_err()
        );
        let m_coord = store
            .set_orchestration_mode(
                "shop",
                OrchestrationMode::Coordinator,
                Some(Some("nhons-macbook-pro/t112".into())),
                Actor::Human,
            )
            .unwrap();
        assert!(m_coord.autopilot);
        assert_eq!(
            effective_orchestration_mode(&m_coord),
            OrchestrationMode::Coordinator
        );
        assert_eq!(
            m_coord.coordinator_terminal.as_deref(),
            Some("nhons-macbook-pro/t112")
        );

        let m_off = store.set_autopilot("shop", false, Actor::Human).unwrap();
        assert!(!m_off.autopilot);
        assert_eq!(
            effective_orchestration_mode(&m_off),
            OrchestrationMode::Observer
        );

        let m_back = store.set_autopilot("shop", true, Actor::Human).unwrap();
        assert!(m_back.autopilot);
        assert_eq!(
            effective_orchestration_mode(&m_back),
            OrchestrationMode::Coordinator
        );

        let card = store
            .create_card("shop", Some("FD-1"), "Add checkout", None, vec![], None)
            .unwrap();
        let board = load_board(&ws_dir).unwrap();
        let prompt = build_agent_prompt(&m_back, &board.columns[1], &card);
        assert!(prompt.contains("flightdeck board ask shop FD-1"));
        assert!(prompt.contains("flightdeck board report shop FD-1"));

        for i in 1..=65 {
            append_coord_event(
                &ws_dir,
                "worker_done",
                "FD-1",
                format!("event {i}"),
                None,
                None,
                1000 + i,
            )
            .unwrap();
        }
        let inbox = store.list_coord_inbox("shop").unwrap();
        assert_eq!(inbox.len(), 60);
        assert_eq!(inbox.last().unwrap().summary, "event 65");

        let view = store.view_json();
        let ws_v = &view["workspaces"][0];
        assert_eq!(ws_v["orchestration_mode"], "coordinator");
        assert_eq!(ws_v["coordinator_terminal"], "nhons-macbook-pro/t112");
        assert_eq!(ws_v["coordinator_tool"], "claude");
        assert_eq!(ws_v["pending_asks"], 0);
        assert_eq!(ws_v["coord_inbox"].as_array().unwrap().len(), 60);
        assert!(ws_v["cards"][0]["asks"].is_array());

        let ctx = store.workspace_context_json("shop").unwrap();
        assert_eq!(ctx["orchestration_mode"], "coordinator");
        assert_eq!(ctx["manifest"]["orchestration_mode"], "coordinator");
        assert_eq!(ctx["coordinator_tool"], "claude");
        assert_eq!(ctx["coord_inbox"].as_array().unwrap().len(), 60);

        let exp = store.export_workspace_json("shop").unwrap();
        assert_eq!(exp["orchestration_mode"], "coordinator");
        assert_eq!(exp["coordinator_terminal"], "nhons-macbook-pro/t112");
        assert!(exp["cards"][0]["asks"].is_array());

        let _ = std::fs::remove_dir_all(&root);
    }
}
