//! Remote machine workspace bridge using argv-only `hc exec --on <machine> -- flightdeck board ...`.

use std::collections::HashMap;
use std::process::Command;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use super::{BoardStore, RemoteSnapshot};
use crate::machine::{self, WorkspaceEntry};

pub(crate) fn validate_remote_id(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        || !trimmed.chars().any(|c| c.is_ascii_alphanumeric())
    {
        return Err(format!(
            "invalid {label} {raw:?} (allowed: A-Z, a-z, 0-9, ., _, -; no leading -)"
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_remote_root(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c == '\0') {
        return Err(format!("invalid remote_root {raw:?}"));
    }
    Ok(trimmed.to_string())
}

/// Checks whether a failed `flightdeck board export` error indicates an older remote CLI
/// that does not implement the `export` subcommand yet.
pub(crate) fn is_unknown_export_command_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("lightweight herdr app companion")
        || lower.contains("flightdeck board context")
        || lower.contains("unknown command")
        || lower.contains("unknown subcommand")
        || lower.contains("unrecognized")
}

/// Fetches a single workspace snapshot from a remote machine via `hc exec --on <machine>`,
/// preferring full `flightdeck board export` and falling back to `flightdeck board context`
/// only when the remote CLI reports an unknown command.
pub fn fetch_remote_context(machine: &str, remote_ws_id: &str) -> Result<Value, String> {
    let valid_ws = validate_remote_id(remote_ws_id, "remote_ws_id")?;
    match proxy_remote_board_cli(machine, &["export".into(), valid_ws.clone()]) {
        Ok(val) => Ok(val),
        Err(err) if is_unknown_export_command_error(&err) => {
            proxy_remote_board_cli(machine, &["context".into(), valid_ws])
        }
        Err(err) => Err(err),
    }
}

/// Proxies a `flightdeck board <args...>` command to a remote machine using argv-only `hc exec`
/// with zero shell interpolation and a 15-second timeout.
pub fn proxy_remote_board_cli(machine: &str, args: &[String]) -> Result<Value, String> {
    let valid_machine = machine::validate_machine_name(machine)?;
    if args.is_empty() {
        return Err("remote board CLI args must not be empty".into());
    }
    for arg in args {
        if arg.chars().any(|c| c.is_control() || c == '\0') {
            return Err(format!("invalid control character in remote arg {arg:?}"));
        }
    }

    let mut cmd = Command::new("hc");
    cmd.args([
        "exec",
        "--on",
        &valid_machine,
        "--timeout",
        "15",
        "--",
        "flightdeck",
        "board",
    ]);
    cmd.args(args);

    let out = cmd.output().map_err(|e| {
        format!("remote machine {valid_machine:?} offline or unreachable (hc spawn failed: {e})")
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(format!(
            "remote machine {valid_machine:?} offline or command failed: {detail}"
        ));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "remote machine {valid_machine:?} returned empty response"
        ));
    }
    serde_json::from_str(trimmed)
        .map_err(|e| format!("remote machine {valid_machine:?} returned invalid JSON: {e}"))
}

fn normalize_remote_card(raw: &Value) -> Value {
    let mut obj = raw.as_object().cloned().unwrap_or_default();
    for key in [
        "scopes",
        "needs",
        "tracks",
        "evidence",
        "screenshots",
        "decisions",
        "asks",
        "brief",
        "steps",
    ] {
        if !obj.get(key).is_some_and(Value::is_array) {
            obj.insert(key.into(), json!([]));
        }
    }

    let brief_empty = obj
        .get("brief")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    if brief_empty && let Some(body) = obj.get("body").and_then(Value::as_str) {
        let lines: Vec<Value> = body
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| json!(l))
            .collect();
        if !lines.is_empty() {
            obj.insert("brief".into(), Value::Array(lines));
        }
    }
    if !obj.get("body").is_some_and(Value::is_string)
        && let Some(arr) = obj.get("brief").and_then(Value::as_array)
    {
        let joined: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
        if !joined.is_empty() {
            obj.insert("body".into(), json!(joined.join("\n")));
        }
    }
    if !obj
        .get("brief_first")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
        && let Some(first) = obj
            .get("brief")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
    {
        obj.insert("brief_first".into(), json!(first));
    }

    if !obj.get("pending_decisions").is_some_and(Value::is_u64)
        && let Some(decs) = obj.get("decisions").and_then(Value::as_array)
    {
        let pending = decs
            .iter()
            .filter(|d| d.get("picked").is_none_or(Value::is_null))
            .count();
        obj.insert("pending_decisions".into(), json!(pending));
    }
    if !obj.get("pending_asks").is_some_and(Value::is_u64)
        && let Some(asks) = obj.get("asks").and_then(Value::as_array)
    {
        let pending = asks
            .iter()
            .filter(|a| a.get("answered_at_ms").is_none_or(Value::is_null))
            .count();
        obj.insert("pending_asks".into(), json!(pending));
    }
    if (!obj.get("checks_ok").is_some_and(Value::is_u64)
        || !obj.get("checks_total").is_some_and(Value::is_u64))
        && let Some(ev) = obj.get("evidence").and_then(Value::as_array)
    {
        let total = ev.len();
        let ok_count = ev
            .iter()
            .filter(|e| e.get("ok").and_then(Value::as_bool).unwrap_or(false))
            .count();
        obj.insert("checks_ok".into(), json!(ok_count));
        obj.insert("checks_total".into(), json!(total));
    }
    if !obj.get("steps_count").is_some_and(Value::is_u64)
        && let Some(steps) = obj.get("steps").and_then(Value::as_array)
    {
        obj.insert("steps_count".into(), json!(steps.len()));
    }

    if !obj.contains_key("attempt_epoch") {
        obj.insert("attempt_epoch".into(), json!(1));
    }
    if !obj.contains_key("stale_evidence") {
        obj.insert("stale_evidence".into(), json!(false));
    }
    if !obj.contains_key("priority") {
        obj.insert("priority".into(), json!(0));
    }
    Value::Object(obj)
}

pub(crate) fn extract_remote_project_key(
    entry: &WorkspaceEntry,
    snap: Option<&RemoteSnapshot>,
) -> Option<String> {
    let from_snap = snap
        .and_then(|s| s.context.as_ref())
        .and_then(|ctx| {
            ctx.get("project_key")
                .and_then(Value::as_str)
                .or_else(|| ctx["manifest"].get("project_key").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| machine::normalize_git_remote_key(s).unwrap_or_else(|| s.to_ascii_lowercase()));
    from_snap.or_else(|| {
        entry
            .project_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| machine::normalize_git_remote_key(s).unwrap_or_else(|| s.to_ascii_lowercase()))
    })
}

pub(crate) fn workspace_view_from_snapshot(
    entry: &WorkspaceEntry,
    snap: Option<&RemoteSnapshot>,
) -> (Value, Vec<Value>, Vec<Value>) {
    let machine_name = entry.machine.as_deref().unwrap_or("");
    let offline = snap.is_none_or(|s| s.offline || s.context.is_none());
    let ctx = snap.and_then(|s| s.context.as_ref());
    let project_key = extract_remote_project_key(entry, snap);

    let Some(ctx) = ctx else {
        let fallback_name = entry.remote_ws_id.as_deref().unwrap_or(&entry.id);
        let ws = json!({
            "id": entry.id,
            "name": fallback_name,
            "group": "Remote",
            "project_key": project_key,
            "root": entry.root,
            "profile": Value::Null,
            "isolation": "worktree-pr",
            "tracker": "local",
            "mode_label": format!("Remote · {machine_name}"),
            "scopes": [],
            "repos": [],
            "max_attempts": 3,
            "state_repo": Value::Null,
            "autopilot": false,
            "orchestration_mode": "observer",
            "coordinator_terminal": Value::Null,
            "coordinator_tool": "claude",
            "pending_asks": 0,
            "coord_inbox": [],
            "autopilot_tool": "agy",
            "autopilot_review_tool": "claude",
            "autopilot_timeout_mins": 25,
            "gh_repo": Value::Null,
            "gh_label": Value::Null,
            "id_prefix": Value::Null,
            "remote_machine": machine_name,
            "remote_ws_id": entry.remote_ws_id,
            "remote_offline": true,
            "is_demo": false,
            "overlaps": [],
            "columns": [],
            "cards": [],
        });
        return (ws, Vec::new(), Vec::new());
    };

    let manifest = &ctx["manifest"];
    let name = manifest["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or(entry.remote_ws_id.as_deref())
        .unwrap_or(&entry.id);
    let group = manifest["group"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Remote");
    let columns = ctx["columns"].as_array().cloned().unwrap_or_default();
    let cards: Vec<Value> = ctx["cards"]
        .as_array()
        .map(|arr| arr.iter().map(normalize_remote_card).collect())
        .unwrap_or_default();
    let overlaps = ctx["overlaps"].as_array().cloned().unwrap_or_default();
    let repos = ctx
        .get("repos")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .or_else(|| manifest["repos"].as_array())
        .cloned()
        .unwrap_or_default();

    let col_map: HashMap<&str, &Value> = columns
        .iter()
        .filter_map(|c| c["id"].as_str().map(|id| (id, c)))
        .collect();

    let mut gates = Vec::new();
    let mut needs = Vec::new();
    for card in &cards {
        let card_id = card["id"].as_str().unwrap_or("");
        let card_col = card["col"].as_str().unwrap_or("");
        let title = card["title"].as_str().unwrap_or("");
        let col_val = col_map.get(card_col).copied();
        let kind = col_val.and_then(|c| c["kind"].as_str()).unwrap_or("");
        let is_gate = kind == "gate";
        let is_done = kind == "done";
        let col_name = col_val.and_then(|c| c["name"].as_str()).unwrap_or(card_col);
        let approve_label = col_val
            .and_then(|c| c["approve_label"].as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Approve");
        let stale_evidence = card["stale_evidence"].as_bool().unwrap_or(false);
        let active_hold = card["hold_reason"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let pending_decisions = card["pending_decisions"].as_u64().unwrap_or(0) as usize;
        let checks_ok = card["checks_ok"].as_u64().unwrap_or(0) as usize;
        let checks_total = card["checks_total"].as_u64().unwrap_or(0) as usize;
        let attempt_epoch = card["attempt_epoch"].as_u64().unwrap_or(1);

        if is_gate {
            gates.push(json!({
                "workspace_id": entry.id,
                "workspace_name": name,
                "group": group,
                "card_id": card_id,
                "title": title,
                "col_id": card_col,
                "col_name": col_name,
                "approve_label": approve_label,
                "stale_evidence": stale_evidence,
                "hold_reason": active_hold,
                "pending_decisions": pending_decisions,
                "brief_first": card["brief_first"].as_str().unwrap_or(""),
            }));
        }
        if !is_done && (is_gate || active_hold.is_some() || stale_evidence || pending_decisions > 0)
        {
            let needs_kind = if pending_decisions > 0 {
                "decide"
            } else if active_hold.is_some() || stale_evidence {
                "fix"
            } else {
                "approve"
            };
            needs.push(json!({
                "workspace_id": entry.id,
                "workspace_name": name,
                "workspace_group": group,
                "card_id": card_id,
                "title": title,
                "col": card_col,
                "col_name": col_name,
                "approve_label": approve_label,
                "stale_evidence": stale_evidence,
                "hold_reason": active_hold,
                "pending_decisions": pending_decisions,
                "needs_kind": needs_kind,
                "checks_ok": checks_ok,
                "checks_total": checks_total,
                "owner_machine": card["owner_machine"],
                "attempt_epoch": attempt_epoch,
            }));
        }
    }

    let redacted_state_repo = manifest["state_repo"]
        .as_str()
        .map(machine::redact_repo_url)
        .filter(|s| !s.is_empty());
    let autopilot_flag = manifest["autopilot"].as_bool().unwrap_or(false);
    let orch_mode = manifest["orchestration_mode"]
        .as_str()
        .or_else(|| ctx["orchestration_mode"].as_str())
        .map(str::trim)
        .filter(|s| matches!(*s, "observer" | "coordinator" | "autopilot"))
        .unwrap_or(if autopilot_flag {
            "autopilot"
        } else {
            "observer"
        });
    let coordinator_terminal = manifest
        .get("coordinator_terminal")
        .filter(|v| !v.is_null())
        .or_else(|| ctx.get("coordinator_terminal").filter(|v| !v.is_null()))
        .cloned()
        .unwrap_or(Value::Null);
    let coordinator_tool = manifest["coordinator_tool"]
        .as_str()
        .or_else(|| ctx["coordinator_tool"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("claude");
    let pending_asks: usize = cards
        .iter()
        .map(|c| c["pending_asks"].as_u64().unwrap_or(0) as usize)
        .sum();
    let coord_inbox = ctx["coord_inbox"].as_array().cloned().unwrap_or_default();
    let ws = json!({
        "id": entry.id,
        "name": name,
        "group": group,
        "project_key": project_key,
        "root": entry.root,
        "profile": Value::Null,
        "isolation": manifest["isolation"].as_str().unwrap_or("worktree-pr"),
        "tracker": manifest["tracker"].as_str().unwrap_or("local"),
        "mode_label": manifest["mode_label"].as_str().unwrap_or(""),
        "scopes": manifest["scopes"].as_array().cloned().unwrap_or_default(),
        "repos": repos,
        "max_attempts": manifest["max_attempts"].as_u64().unwrap_or(3),
        "state_repo": redacted_state_repo,
        "sync_enabled": manifest["sync_enabled"].as_bool().unwrap_or(false),
        "autopilot": autopilot_flag,
        "orchestration_mode": orch_mode,
        "coordinator_terminal": coordinator_terminal,
        "coordinator_tool": coordinator_tool,
        "pending_asks": pending_asks,
        "coord_inbox": coord_inbox,
        "autopilot_tool": manifest["autopilot_tool"].as_str().unwrap_or("agy"),
        "autopilot_review_tool": manifest["autopilot_review_tool"].as_str().unwrap_or("claude"),
        "autopilot_timeout_mins": manifest["autopilot_timeout_mins"].as_u64().unwrap_or(25),
        "autopilot_machine": manifest["autopilot_machine"],
        "autopilot_workers": manifest["autopilot_workers"],
        "allow_parallel_scopes": manifest["allow_parallel_scopes"].as_bool().unwrap_or(false),
        "autopilot_skip_permissions": manifest["autopilot_skip_permissions"].as_bool().unwrap_or(false),
        "gh_repo": manifest["gh_repo"],
        "gh_label": manifest["gh_label"],
        "id_prefix": manifest["id_prefix"],
        "remote_machine": machine_name,
        "remote_ws_id": entry.remote_ws_id,
        "remote_offline": offline,
        "is_demo": false,
        "overlaps": overlaps,
        "columns": columns,
        "cards": cards,
    });
    (ws, gates, needs)
}

impl BoardStore {
    /// Returns `(machine, remote_ws_id)` for a registered remote workspace by reading only
    /// `workspaces.json`, avoiding local board scans and screenshot staging.
    pub fn remote_target(&self, ws_id: &str) -> Option<(String, String)> {
        let reg = machine::load_registry_from(&self.registry_path);
        let entry = reg.workspaces.into_iter().find(|w| w.id == ws_id)?;
        let machine = entry.machine?;
        let remote_ws = entry.remote_ws_id.unwrap_or(entry.id);
        Some((machine, remote_ws))
    }

    /// Registers a workspace hosted on a remote machine in `workspaces.json` for `hc exec` bridging.
    pub fn register_remote_workspace(
        &self,
        machine: &str,
        remote_ws_id: &str,
        remote_root: &str,
        local_id: Option<&str>,
    ) -> Result<WorkspaceEntry, String> {
        let valid_machine = machine::validate_machine_name(machine)?;
        let valid_remote_ws = validate_remote_id(remote_ws_id, "remote_ws_id")?;
        let valid_root = validate_remote_root(remote_root)?;
        let id = match local_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(custom) => validate_remote_id(custom, "local_id")?,
            None => valid_remote_ws.clone(),
        };

        let entry = WorkspaceEntry {
            id,
            root: valid_root,
            machine: Some(valid_machine),
            remote_ws_id: Some(valid_remote_ws),
            project_key: None,
        };

        {
            let _lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut reg = machine::load_registry_from(&self.registry_path);
            let same_remote = |w: &WorkspaceEntry| {
                w.machine == entry.machine && w.remote_ws_id == entry.remote_ws_id
            };
            if let Some(conflict) = reg
                .workspaces
                .iter()
                .find(|w| w.id == entry.id && !same_remote(w))
            {
                return Err(format!(
                    "workspace id {:?} is already registered at {} (specify local_id)",
                    entry.id, conflict.root
                ));
            }
            if let Some(slot) = reg.workspaces.iter_mut().find(|w| same_remote(w)) {
                *slot = entry.clone();
            } else {
                reg.workspaces.push(entry.clone());
            }
            machine::save_registry_to(&self.registry_path, &reg)?;
        }
        self.refresh_and_bump();
        Ok(entry)
    }

    /// Refreshes cached remote workspace snapshots via `fetch_remote_context` without holding
    /// the store lock across subprocess calls. Returns `true` when any snapshot changed.
    pub fn refresh_remote_workspaces(&self) -> bool {
        let reg = machine::load_registry_from(&self.registry_path);
        let remote_entries: Vec<WorkspaceEntry> = reg
            .workspaces
            .into_iter()
            .filter(|w| w.machine.is_some())
            .collect();
        if remote_entries.is_empty() {
            return false;
        }

        let mut fetched = Vec::with_capacity(remote_entries.len());
        for entry in remote_entries {
            let Some(ref machine_name) = entry.machine else {
                continue;
            };
            let target_ws = entry.remote_ws_id.as_deref().unwrap_or(&entry.id);
            let result = fetch_remote_context(machine_name, target_ws);
            fetched.push((entry.id, result));
        }

        let changed = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut any_changed = false;
            for (ws_id, result) in fetched {
                let prev = st.remote_snapshots.get(&ws_id).cloned();
                let next = match result {
                    Ok(ctx) => RemoteSnapshot {
                        context: Some(ctx),
                        offline: false,
                    },
                    Err(_) => RemoteSnapshot {
                        context: prev.as_ref().and_then(|p| p.context.clone()),
                        offline: true,
                    },
                };
                if prev.as_ref() != Some(&next) {
                    st.remote_snapshots.insert(ws_id, next);
                    any_changed = true;
                }
            }
            any_changed
        };

        if changed {
            self.version.fetch_add(1, Ordering::SeqCst);
            (self.on_change)();
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "flightdeck-remote-{label}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn register_remote_workspace_validation_offline_and_cached_view() {
        let root = temp_dir("bridge");
        let local_ws = root.join("bfg");
        std::fs::create_dir_all(&local_ws).unwrap();

        let store = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(|| {}),
        );
        store
            .init_and_register(&local_ws, "simple", Some("BFG"), Some("Company"))
            .unwrap();

        assert!(
            store
                .register_remote_workspace("-evil", "shopms", "/Users/n/shopms", None)
                .is_err()
        );
        assert!(
            store
                .register_remote_workspace("nhons-macbook-pro", "../bad", "/Users/n/shopms", None)
                .is_err()
        );
        assert!(
            store
                .register_remote_workspace("nhons-macbook-pro", "shopms", "   ", None)
                .is_err()
        );
        assert!(
            store
                .register_remote_workspace("nhons-macbook-pro", "bfg", "/Users/n/bfg", None)
                .is_err()
        );

        let entry = store
            .register_remote_workspace("nhons-macbook-pro", "bfg", "/Users/n/bfg", Some("bfg-mbp"))
            .unwrap();
        assert_eq!(entry.id, "bfg-mbp");
        assert_eq!(entry.machine.as_deref(), Some("nhons-macbook-pro"));
        assert_eq!(entry.remote_ws_id.as_deref(), Some("bfg"));
        assert_eq!(
            store.remote_target("bfg-mbp"),
            Some(("nhons-macbook-pro".into(), "bfg".into()))
        );
        assert_eq!(store.remote_target("bfg"), None);
        assert_eq!(store.remote_target("missing"), None);

        let updated = store
            .register_remote_workspace(
                "nhons-macbook-pro",
                "bfg",
                "/Users/n/projects/bfg",
                Some("bfg-mbp"),
            )
            .unwrap();
        assert_eq!(updated.root, "/Users/n/projects/bfg");

        assert!(
            store
                .create_card("bfg-mbp", None, "Local op on remote", None, vec![], None)
                .is_err()
        );

        let view_offline = store.view_json();
        let ws_list = view_offline["workspaces"].as_array().unwrap();
        assert_eq!(ws_list.len(), 2);
        let remote_ws = ws_list.iter().find(|w| w["id"] == "bfg-mbp").unwrap();
        assert_eq!(remote_ws["remote_machine"], "nhons-macbook-pro");
        assert_eq!(remote_ws["remote_offline"], true);
        assert!(remote_ws["cards"].as_array().unwrap().is_empty());

        let local_view = ws_list.iter().find(|w| w["id"] == "bfg").unwrap();
        assert!(local_view["remote_machine"].is_null());
        assert_eq!(local_view["remote_offline"], false);

        {
            let mut st = store.state.lock().unwrap();
            st.remote_snapshots.insert(
                "bfg-mbp".into(),
                RemoteSnapshot {
                    context: Some(json!({
                        "manifest": {
                            "id": "bfg",
                            "name": "BFG Remote",
                            "group": "Company",
                            "isolation": "worktree-pr",
                            "tracker": "local",
                            "mode_label": "Multi-repo",
                            "scopes": ["api"],
                            "repos": [],
                            "max_attempts": 3,
                            "autopilot": true,
                            "autopilot_tool": "agy",
                            "autopilot_review_tool": "claude",
                            "autopilot_timeout_mins": 25
                        },
                        "columns": [
                            {"id": "todo", "name": "Todo", "kind": "queue"},
                            {"id": "gate", "name": "Merge Gate", "kind": "gate", "approve_label": "Merge"}
                        ],
                        "cards": [
                            {
                                "id": "R-1",
                                "title": "Remote gate card",
                                "col": "gate",
                                "stale_evidence": false,
                                "hold_reason": null,
                                "pending_decisions": 0,
                                "checks_ok": 2,
                                "checks_total": 2,
                                "attempt_epoch": 1
                            }
                        ],
                        "overlaps": []
                    })),
                    offline: false,
                },
            );
        }

        let view_online = store.view_json();
        let ws_online = view_online["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["id"] == "bfg-mbp")
            .unwrap();
        assert_eq!(ws_online["remote_offline"], false);
        assert_eq!(ws_online["name"], "BFG Remote");
        assert_eq!(ws_online["autopilot"], true);
        let r_cards = ws_online["cards"].as_array().unwrap();
        assert_eq!(r_cards.len(), 1);
        assert!(r_cards[0]["evidence"].is_array());
        assert!(r_cards[0]["decisions"].is_array());
        assert!(
            view_online["all_gates"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["workspace_id"] == "bfg-mbp" && g["card_id"] == "R-1")
        );

        assert!(proxy_remote_board_cli("-bad", &["list".into()]).is_err());
        assert!(proxy_remote_board_cli("box", &[]).is_err());
        assert!(proxy_remote_board_cli("box", &["bad\narg".into()]).is_err());
        assert!(fetch_remote_context("box", "-evil").is_err());

        store.unregister_workspace("bfg-mbp").unwrap();
        assert!(!store.refresh_remote_workspaces());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remote_export_fidelity_and_unknown_command_detection() {
        assert!(is_unknown_export_command_error(
            "remote machine \"box\" offline or command failed: flightdeck: lightweight Herdr App companion"
        ));
        assert!(is_unknown_export_command_error("unknown subcommand export"));
        assert!(!is_unknown_export_command_error(
            "remote machine \"box\" offline or unreachable (connection refused)"
        ));

        let entry = WorkspaceEntry {
            id: "shopms".into(),
            root: "/Users/n/shopms".into(),
            machine: Some("nhons-macbook-pro".into()),
            remote_ws_id: Some("shopms".into()),
            project_key: None,
        };
        let snap = RemoteSnapshot {
            context: Some(json!({
                "project_key": "github.com/thanhnhoncntt/shopms",
                "manifest": {
                    "id": "shopms",
                    "name": "ShopMS",
                    "group": "Personal",
                    "project_key": "github.com/thanhnhoncntt/shopms",
                    "orchestration_mode": "coordinator",
                    "coordinator_terminal": "nhons-macbook-pro/t112",
                    "coordinator_tool": "claude"
                },
                "coord_inbox": [
                    {"id": "ev-1", "kind": "worker_ask", "card_id": "FD-9", "summary": "Need spec", "created_at_ms": 10}
                ],
                "columns": [
                    {"id": "gate", "name": "Gate", "kind": "gate", "approve_label": "Ship"}
                ],
                "cards": [
                    {
                        "id": "FD-9",
                        "title": "Preserve rich remote card",
                        "col": "gate",
                        "body": "First line\nSecond line",
                        "steps": [{"name": "Verify", "status": "ok", "summary": "All green", "dur": "3m", "log": "ok"}],
                        "evidence": [{"text": "pytest 10/10", "ok": true}],
                        "decisions": [{"id": "D1", "title": "Mode", "options": [{"title": "A", "desc": ""}], "picked": null}],
                        "asks": [{"id": "ask-1", "question": "Need spec", "created_at_ms": 10}],
                        "tracks": [{"label": "api", "status": "review", "repo": "api", "branch": "fd/9", "worktree": "", "pr": "#99"}],
                        "screenshots": [{"label": "UI", "path": ".flightdeck/e/ui.png", "caption": "Done"}]
                    }
                ],
                "overlaps": []
            })),
            offline: false,
        };

        let (ws, gates, needs) = workspace_view_from_snapshot(&entry, Some(&snap));
        assert_eq!(ws["project_key"], "github.com/thanhnhoncntt/shopms");
        assert_eq!(ws["orchestration_mode"], "coordinator");
        assert_eq!(ws["coordinator_terminal"], "nhons-macbook-pro/t112");
        assert_eq!(ws["coordinator_tool"], "claude");
        assert_eq!(ws["pending_asks"], 1);
        assert_eq!(ws["coord_inbox"].as_array().unwrap().len(), 1);
        let card = &ws["cards"][0];
        assert_eq!(card["asks"].as_array().unwrap().len(), 1);
        assert_eq!(card["pending_asks"], 1);
        assert_eq!(card["body"], "First line\nSecond line");
        assert_eq!(card["brief"][0], "First line");
        assert_eq!(card["brief"][1], "Second line");
        assert_eq!(card["brief_first"], "First line");
        assert_eq!(card["steps"][0]["summary"], "All green");
        assert_eq!(card["evidence"][0]["text"], "pytest 10/10");
        assert_eq!(card["decisions"][0]["title"], "Mode");
        assert_eq!(card["tracks"][0]["pr"], "#99");
        assert_eq!(card["screenshots"][0]["label"], "UI");
        assert_eq!(card["checks_ok"], 1);
        assert_eq!(card["checks_total"], 1);
        assert_eq!(card["pending_decisions"], 1);
        assert_eq!(gates.len(), 1);
        assert_eq!(gates[0]["brief_first"], "First line");
        assert_eq!(needs.len(), 1);
        assert_eq!(needs[0]["needs_kind"], "decide");
    }
}
