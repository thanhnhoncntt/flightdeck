//! Lightweight localhost TCP + Unix socket JSON-lines server for Flightdeck Routines & Board.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::board::autopilot::{CoordinatorMessenger, HcCoordinatorMessenger, HcDispatchExecutor};
use crate::board::{
    self, Actor, BatchCardInput, BoardStore, Card, ColumnDef, EvidenceBadge, OrchestrationMode,
    ProjectPatch, WorkerReport,
};
use crate::machine::{self, MachineConfig};
use crate::paths;
use crate::routine;
use crate::runner::Runner;

const KEEPALIVE: Duration = Duration::from_secs(10);
const BOARD_RELOAD_TICK: Duration = Duration::from_secs(5);

struct HubNotifier {
    lock: Mutex<()>,
    cv: Condvar,
}

impl HubNotifier {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            lock: Mutex::new(()),
            cv: Condvar::new(),
        })
    }

    fn signal(&self) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cv.notify_all();
    }

    fn wait_until(&self, timeout: Duration, mut ready: impl FnMut() -> bool) -> bool {
        let guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let (_guard, result) = self
            .cv
            .wait_timeout_while(guard, timeout, |_| !ready())
            .unwrap_or_else(|e| e.into_inner());
        !result.timed_out() || ready()
    }
}

fn random_token() -> String {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && f.read_exact(&mut buf).is_ok()
    {
        return buf.iter().map(|b| format!("{b:02x}")).collect();
    }
    format!("{:016x}{:016x}", paths::now_ms(), std::process::id())
}

/// Runs the Flightdeck routines & board hub until terminated.
pub fn run_hub() -> Result<(), String> {
    let sock_path = paths::hub_sock();
    if UnixStream::connect(&sock_path).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&sock_path);
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let tcp = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("tcp bind failed: {e}"))?;
    let port = tcp.local_addr().map_err(|e| e.to_string())?.port();
    let unix = UnixListener::bind(&sock_path).map_err(|e| format!("unix bind failed: {e}"))?;
    let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));

    let token = random_token();
    let info = json!({
        "host": "127.0.0.1",
        "port": port,
        "token": token,
        "pid": std::process::id(),
        "version": env!("CARGO_PKG_VERSION"),
    });
    paths::write_json(&paths::hub_json(), &info).map_err(|e| e.to_string())?;
    let _ = std::fs::set_permissions(paths::hub_json(), std::fs::Permissions::from_mode(0o600));
    let _ = std::fs::remove_file(paths::hub_stopped());

    let notifier = HubNotifier::new();
    let runner = Runner::new(
        paths::routines_dir(),
        paths::runs_dir(),
        paths::worktrees_dir(),
    );
    let board_notifier = Arc::clone(&notifier);
    let board = BoardStore::new(
        paths::workspaces_json(),
        paths::machine_json(),
        Arc::new(move || board_notifier.signal()),
    );
    let initial_runner_ver = runner.version();
    runner.start_scheduler();

    let bridge_runner = Arc::clone(&runner);
    let bridge_notifier = Arc::clone(&notifier);
    std::thread::spawn(move || {
        let mut ver = initial_runner_ver;
        loop {
            let next = bridge_runner.wait_change(ver, Duration::from_secs(60));
            if next > ver {
                ver = next;
                bridge_notifier.signal();
            }
        }
    });

    let reload_board = Arc::clone(&board);
    std::thread::spawn(move || {
        let remote_refreshing = Arc::new(AtomicBool::new(false));
        let state_syncing = Arc::new(AtomicBool::new(false));
        let mut tick: u64 = 0;
        loop {
            std::thread::sleep(BOARD_RELOAD_TICK);
            tick = tick.wrapping_add(1);
            reload_board.check_hot_reload();

            if tick.is_multiple_of(2) {
                let cfg = machine::load_machine_from(&paths::machine_json());
                let executor = HcDispatchExecutor::from_machine(&cfg);
                let _ = reload_board.autopilot_tick(None, false, &executor);
            }

            if tick.is_multiple_of(3) {
                let reg = machine::load_registry_from(&paths::workspaces_json());
                if reg.workspaces.iter().any(|w| w.machine.is_some())
                    && remote_refreshing
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    let bg_board = Arc::clone(&reload_board);
                    let flag = Arc::clone(&remote_refreshing);
                    std::thread::spawn(move || {
                        bg_board.refresh_remote_workspaces();
                        flag.store(false, Ordering::SeqCst);
                    });
                }
            }

            if tick.is_multiple_of(4)
                && state_syncing
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                let bg_board = Arc::clone(&reload_board);
                let flag = Arc::clone(&state_syncing);
                std::thread::spawn(move || {
                    let reports = board::state_sync::sync_all_state_repos(&bg_board);
                    if reports.iter().any(|r| r.pulled > 0 || r.pushed > 0) {
                        bg_board.check_hot_reload();
                    }
                    for rep in &reports {
                        if rep.pushed > 0 {
                            board::state_sync::poke_peer_machines(&bg_board, &rep.workspace_id);
                        }
                    }
                    flag.store(false, Ordering::SeqCst);
                });
            }
        }
    });

    let tcp_runner = Arc::clone(&runner);
    let tcp_board = Arc::clone(&board);
    let tcp_notifier = Arc::clone(&notifier);
    let tcp_token = token.clone();
    std::thread::spawn(move || {
        for stream in tcp.incoming().flatten() {
            let r = Arc::clone(&tcp_runner);
            let b = Arc::clone(&tcp_board);
            let n = Arc::clone(&tcp_notifier);
            let tok = tcp_token.clone();
            std::thread::spawn(move || handle_tcp(stream, r, b, n, &tok));
        }
    });

    for stream in unix.incoming().flatten() {
        let r = Arc::clone(&runner);
        let b = Arc::clone(&board);
        std::thread::spawn(move || handle_unix(stream, r, b));
    }
    Ok(())
}

fn handle_tcp(
    stream: TcpStream,
    runner: Arc<Runner>,
    board: Arc<BoardStore>,
    notifier: Arc<HubNotifier>,
    token: &str,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            let _ = write_line(&mut writer, &json!({"ok": false, "error": "invalid JSON"}));
            continue;
        };
        if req["token"].as_str() != Some(token) {
            let _ = write_line(&mut writer, &json!({"ok": false, "error": "unauthorized"}));
            break;
        }
        if req["op"].as_str() == Some("subscribe") {
            serve_subscribe(&mut writer, &runner, &board, &notifier, KEEPALIVE);
            break;
        }
        let resp = dispatch(&runner, &board, &req);
        if write_line(&mut writer, &resp).is_err() {
            break;
        }
    }
}

fn handle_unix(stream: UnixStream, runner: Arc<Runner>, board: Arc<BoardStore>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
        let resp = match serde_json::from_str::<Value>(line.trim()) {
            Ok(req) => dispatch(&runner, &board, &req),
            Err(_) => json!({"ok": false, "error": "invalid JSON"}),
        };
        let _ = write_line(&mut writer, &resp);
    }
}

fn serve_subscribe(
    writer: &mut impl Write,
    runner: &Runner,
    board: &BoardStore,
    notifier: &HubNotifier,
    keepalive: Duration,
) {
    let mut routines_ver = runner.version();
    if write_line(
        writer,
        &json!({"view": "routines", "value": runner.view_json()}),
    )
    .is_err()
    {
        return;
    }
    let mut board_ver = board.version();
    if write_line(
        writer,
        &json!({"view": "board", "value": board.view_json()}),
    )
    .is_err()
    {
        return;
    }
    loop {
        let woken = notifier.wait_until(keepalive, || {
            runner.version() > routines_ver || board.version() > board_ver
        });
        if !woken {
            if writer
                .write_all(b"\n")
                .and_then(|_| writer.flush())
                .is_err()
            {
                break;
            }
            continue;
        }
        let next_r = runner.version();
        if next_r > routines_ver {
            routines_ver = next_r;
            if write_line(
                writer,
                &json!({"view": "routines", "value": runner.view_json()}),
            )
            .is_err()
            {
                break;
            }
        }
        let next_b = board.version();
        if next_b > board_ver {
            board_ver = next_b;
            if write_line(
                writer,
                &json!({"view": "board", "value": board.view_json()}),
            )
            .is_err()
            {
                break;
            }
        }
    }
}

fn write_line(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    writer.write_all(&bytes)?;
    writer.flush()
}

fn dispatch(runner: &Arc<Runner>, board: &Arc<BoardStore>, req: &Value) -> Value {
    match req["op"].as_str().unwrap_or("") {
        "ping" => {
            json!({"ok": true, "version": env!("CARGO_PKG_VERSION"), "background": runner.has_background_work()})
        }
        "state" => json!({"ok": true, "value": runner.view_json(), "board": board.view_json()}),
        "board_state" => json!({"ok": true, "value": board.view_json()}),
        "act" => dispatch_act(
            runner,
            board,
            req["action"].as_str().unwrap_or(""),
            &req["args"],
        ),
        other => json!({"ok": false, "error": format!("unknown op {other:?}")}),
    }
}

fn parse_actor_arg(args: &Value) -> Result<Actor, String> {
    match &args["actor"] {
        Value::Null => Actor::from_opt(None),
        Value::String(raw) => Actor::from_opt(Some(raw.as_str())),
        other => Err(format!(
            "invalid actor {other} (expected \"human\" or \"agent\")"
        )),
    }
}

fn actor_str(actor: Actor) -> &'static str {
    match actor {
        Actor::Human => "human",
        Actor::Agent => "agent",
    }
}

fn validate_cli_id(raw: &str, label: &str) -> Result<String, String> {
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

fn validate_remote_text(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if trimmed.starts_with('-') {
        return Err(format!(
            "{label} cannot start with '-' when targeting a remote workspace"
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c == '\0') {
        return Err(format!(
            "{label} contains invalid control characters for remote proxy"
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_remote_terminal(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.contains('/') {
        return board::validate_terminal_addr(trimmed);
    }
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
        || !trimmed.chars().any(|c| c.is_ascii_alphanumeric())
    {
        return Err(format!(
            "invalid terminal {raw:?} (allowed: A-Z, a-z, 0-9, ., _, -, :; no leading -)"
        ));
    }
    Ok(trimmed.to_string())
}

fn build_remote_move_args(
    remote_ws_id: &str,
    card_id: &str,
    to_col: &str,
    actor: Actor,
) -> Result<Vec<String>, String> {
    let safe_card = validate_cli_id(card_id, "card_id")?;
    let safe_col = validate_cli_id(to_col, "to_col")?;
    Ok(vec![
        "move".into(),
        remote_ws_id.to_string(),
        safe_card,
        safe_col,
        format!("--actor={}", actor_str(actor)),
    ])
}

fn build_remote_revalidate_args(
    remote_ws_id: &str,
    card_id: &str,
    head_sha: Option<&str>,
    evidence: Option<&[EvidenceBadge]>,
    summary: Option<&str>,
) -> Result<Vec<String>, String> {
    let safe_card = validate_cli_id(card_id, "card_id")?;
    let mut cli = vec!["revalidate".into(), remote_ws_id.to_string(), safe_card];
    if let Some(sha) = head_sha.map(str::trim).filter(|x| !x.is_empty()) {
        cli.push(format!("--sha={}", validate_cli_id(sha, "head_sha")?));
    }
    if let Some(sum) = summary.map(str::trim).filter(|x| !x.is_empty()) {
        cli.push(format!(
            "--summary={}",
            validate_remote_text(sum, "summary")?
        ));
    }
    if let Some(ev) = evidence {
        let payload =
            serde_json::to_string(ev).map_err(|e| format!("failed to serialize evidence: {e}"))?;
        cli.push(format!("--evidence={payload}"));
    }
    Ok(cli)
}

fn build_remote_link_terminal_args(
    remote_ws_id: &str,
    card_id: &str,
    terminal: &str,
    track_label: Option<&str>,
) -> Result<Vec<String>, String> {
    let safe_card = validate_cli_id(card_id, "card_id")?;
    let safe_term = validate_remote_terminal(terminal)?;
    let mut cli = vec![
        "link-terminal".into(),
        remote_ws_id.to_string(),
        safe_card,
        safe_term,
    ];
    if let Some(track) = track_label.map(str::trim).filter(|x| !x.is_empty()) {
        cli.push(format!(
            "--track={}",
            validate_remote_text(track, "track_label")?
        ));
    }
    Ok(cli)
}

fn build_remote_run_args(
    remote_ws_id: &str,
    card_id: &str,
    tool: &str,
    machine_opt: Option<&str>,
) -> Result<Vec<String>, String> {
    let safe_card = validate_cli_id(card_id, "card_id")?;
    let safe_tool = validate_cli_id(tool, "tool")?;
    let mut cli = vec![
        "run".into(),
        remote_ws_id.to_string(),
        safe_card,
        format!("--tool={safe_tool}"),
    ];
    if let Some(m) = machine_opt.map(str::trim).filter(|x| !x.is_empty()) {
        cli.push(format!("--machine={}", machine::validate_machine_name(m)?));
    }
    Ok(cli)
}

fn build_remote_report_args(
    remote_ws_id: &str,
    card_id: &str,
    report: &WorkerReport,
) -> Result<Vec<String>, String> {
    let safe_card = validate_cli_id(card_id, "card_id")?;
    let verdict = match report.verdict.trim().to_ascii_lowercase().as_str() {
        "pass" => "pass",
        "fail" => "fail",
        other => return Err(format!("invalid verdict {other:?} (expected pass|fail)")),
    };
    let mut cli = vec![
        "report".into(),
        remote_ws_id.to_string(),
        safe_card,
        format!("--verdict={verdict}"),
    ];
    if let Some(sum) = report
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|x| !x.is_empty())
    {
        cli.push(format!(
            "--summary={}",
            validate_remote_text(sum, "summary")?
        ));
    }
    if let Some(sha) = report
        .head_sha
        .as_deref()
        .map(str::trim)
        .filter(|x| !x.is_empty())
    {
        cli.push(format!("--sha={}", validate_cli_id(sha, "head_sha")?));
    }
    if let Some(ev) = report.evidence.as_ref() {
        let payload =
            serde_json::to_string(ev).map_err(|e| format!("failed to serialize evidence: {e}"))?;
        cli.push(format!("--evidence={payload}"));
    }
    if let Some(ch) = report
        .summary_changed
        .as_deref()
        .map(str::trim)
        .filter(|x| !x.is_empty())
    {
        cli.push(format!(
            "--changed={}",
            validate_remote_text(ch, "summary_changed")?
        ));
    }
    if let Some(ve) = report
        .summary_verified
        .as_deref()
        .map(str::trim)
        .filter(|x| !x.is_empty())
    {
        cli.push(format!(
            "--verified={}",
            validate_remote_text(ve, "summary_verified")?
        ));
    }
    if let Some(rk) = report
        .summary_risk
        .as_deref()
        .map(str::trim)
        .filter(|x| !x.is_empty())
    {
        cli.push(format!(
            "--risk={}",
            validate_remote_text(rk, "summary_risk")?
        ));
    }
    Ok(cli)
}

fn build_remote_patch_args(
    remote_ws_id: &str,
    patch_val: &Value,
    dry_run: bool,
    actor: Actor,
) -> Result<Vec<String>, String> {
    if !patch_val.is_object() {
        return Err("patch must be a JSON object".into());
    }
    let payload =
        serde_json::to_string(patch_val).map_err(|e| format!("failed to serialize patch: {e}"))?;
    let mut cli = vec![
        "patch".into(),
        remote_ws_id.to_string(),
        payload,
        format!("--actor={}", actor_str(actor)),
    ];
    if dry_run {
        cli.push("--dry-run".into());
    }
    Ok(cli)
}

fn build_remote_columns_set_args(
    remote_ws_id: &str,
    columns: &[ColumnDef],
    dry_run: bool,
    actor: Actor,
) -> Result<Vec<String>, String> {
    let payload =
        serde_json::to_string(columns).map_err(|e| format!("failed to serialize columns: {e}"))?;
    let mut cli = vec![
        "columns-set".into(),
        remote_ws_id.to_string(),
        payload,
        format!("--actor={}", actor_str(actor)),
    ];
    if dry_run {
        cli.push("--dry-run".into());
    }
    Ok(cli)
}

enum MutationTarget {
    Local {
        ws_id: String,
        has_state_repo: bool,
    },
    Remote {
        machine: String,
        remote_ws_id: String,
    },
}

fn workspace_has_state_repo(board: &BoardStore, root: &Path) -> bool {
    let manifest_path = root.join(".flightdeck/project.json");
    let Ok(text) = std::fs::read_to_string(&manifest_path) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_str::<board::ProjectManifest>(&text) else {
        return false;
    };
    let machine_cfg = machine::load_machine_from(board.machine_path());
    board::state_sync::effective_state_repo_for(root, &manifest, &machine_cfg).is_some()
}

fn remote_autopilot_peer(board: &BoardStore, local_ws_id: &str) -> Option<(String, String)> {
    let (_, local_root) = board.local_checkout_for_ws(local_ws_id)?;
    let manifest_text =
        std::fs::read_to_string(local_root.join(".flightdeck/project.json")).ok()?;
    let manifest: board::ProjectManifest = serde_json::from_str(&manifest_text).ok()?;
    let target_machine = manifest
        .autopilot_machine
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let machine_cfg = machine::load_machine_from(board.machine_path());
    if target_machine == machine_cfg.machine_id || target_machine == machine_cfg.hc_name {
        return None;
    }
    let local_pk = manifest
        .project_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| board::detect_project_key(&local_root, &manifest))?;

    let reg = machine::load_registry_from(board.registry_path());
    let remote_map = board.remote_snapshots_clone();
    for entry in &reg.workspaces {
        let Some(ref peer_m) = entry.machine else {
            continue;
        };
        if peer_m != target_machine {
            continue;
        }
        let peer_pk =
            board::remote_board::extract_remote_project_key(entry, remote_map.get(&entry.id));
        if peer_pk
            .as_deref()
            .is_some_and(|k| k.eq_ignore_ascii_case(&local_pk))
        {
            let peer_ws = entry.remote_ws_id.as_deref().unwrap_or(&entry.id);
            return Some((peer_m.clone(), peer_ws.to_string()));
        }
    }
    None
}

fn resolve_mutation_target(board: &BoardStore, ws_id: &str) -> MutationTarget {
    if let Some((local_id, local_root)) = board.local_checkout_for_ws(ws_id) {
        let has_state_repo = workspace_has_state_repo(board, &local_root);
        if local_id == ws_id || has_state_repo {
            return MutationTarget::Local {
                ws_id: local_id,
                has_state_repo,
            };
        }
    }
    if let Some((machine, remote_ws_id)) = board.remote_target(ws_id) {
        return MutationTarget::Remote {
            machine,
            remote_ws_id,
        };
    }
    MutationTarget::Local {
        ws_id: ws_id.to_string(),
        has_state_repo: false,
    }
}

fn spawn_state_sync(board: &Arc<BoardStore>, ws_id: &str, poke_on_synced: bool) {
    let bg_board = Arc::clone(board);
    let target_ws = ws_id.to_string();
    std::thread::spawn(move || {
        if let Ok(report) = board::state_sync::sync_workspace_state(&bg_board, &target_ws)
            && (report.pushed > 0 || (poke_on_synced && report.status == "synced"))
        {
            board::state_sync::poke_peer_machines(&bg_board, &report.workspace_id);
        }
    });
}

fn build_remote_create_args(
    remote_ws_id: &str,
    title: &str,
    col: Option<&str>,
    id: Option<&str>,
    scopes: &[String],
    body: Option<&str>,
) -> Result<Vec<String>, String> {
    let safe_title = validate_remote_text(title, "title")?;
    let mut cli = vec!["create".into(), remote_ws_id.to_string(), safe_title];
    if let Some(c) = col.map(str::trim).filter(|x| !x.is_empty()) {
        cli.push(format!("--col={}", validate_cli_id(c, "column id")?));
    }
    if let Some(cid) = id.map(str::trim).filter(|x| !x.is_empty()) {
        cli.push(format!("--id={}", validate_cli_id(cid, "card id")?));
    }
    if !scopes.is_empty() {
        let mut clean_scopes = Vec::with_capacity(scopes.len());
        for sc in scopes {
            let trimmed = sc.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with('-')
                || trimmed.contains(',')
                || trimmed.chars().any(|c| c.is_control() || c == '\0')
            {
                return Err(format!("invalid remote scope {sc:?}"));
            }
            clean_scopes.push(trimmed.to_string());
        }
        if !clean_scopes.is_empty() {
            cli.push(format!("--scope={}", clean_scopes.join(",")));
        }
    }
    if let Some(b) = body.map(str::trim).filter(|x| !x.is_empty()) {
        let safe_body = validate_remote_text(b, "body")?;
        cli.push(format!("--body={safe_body}"));
    }
    Ok(cli)
}

fn build_remote_approve_args(
    remote_ws_id: &str,
    card_id: &str,
    decisions: &HashMap<String, usize>,
    actor: Actor,
    run_hook: bool,
) -> Result<Vec<String>, String> {
    let safe_card = validate_cli_id(card_id, "card_id")?;
    let mut cli = vec!["approve".into(), remote_ws_id.to_string(), safe_card];
    let mut pairs: Vec<(&String, &usize)> = decisions.iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    for (k, v) in pairs {
        let safe_key = validate_cli_id(k, "decision id")?;
        cli.push(format!("{safe_key}={v}"));
    }
    cli.push(format!("--actor={}", actor_str(actor)));
    if run_hook {
        cli.push("--run-hook".into());
    }
    Ok(cli)
}

fn build_remote_bounce_args(
    remote_ws_id: &str,
    card_id: &str,
    note: Option<&str>,
) -> Result<Vec<String>, String> {
    let safe_card = validate_cli_id(card_id, "card_id")?;
    let mut cli = vec!["bounce".into(), remote_ws_id.to_string(), safe_card];
    if let Some(n) = note.map(str::trim).filter(|x| !x.is_empty()) {
        cli.push(validate_remote_text(n, "note")?);
    }
    Ok(cli)
}

fn build_remote_resume_args(
    remote_ws_id: &str,
    card_id: &str,
    actor: Actor,
) -> Result<Vec<String>, String> {
    let safe_card = validate_cli_id(card_id, "card_id")?;
    Ok(vec![
        "resume".into(),
        remote_ws_id.to_string(),
        safe_card,
        format!("--actor={}", actor_str(actor)),
    ])
}

fn build_remote_delete_args(
    remote_ws_id: &str,
    card_id: &str,
    actor: Actor,
) -> Result<Vec<String>, String> {
    let safe_card = validate_cli_id(card_id, "card_id")?;
    Ok(vec![
        "delete".into(),
        remote_ws_id.to_string(),
        safe_card,
        format!("--actor={}", actor_str(actor)),
    ])
}

fn build_remote_mode_args(
    remote_ws_id: &str,
    mode: OrchestrationMode,
    coordinator_terminal: Option<Option<&str>>,
    actor: Actor,
) -> Result<Vec<String>, String> {
    let mut cli = vec![
        "mode".into(),
        remote_ws_id.to_string(),
        mode.as_str().to_string(),
    ];
    match coordinator_terminal {
        Some(Some(term)) => {
            cli.push(format!(
                "--coordinator={}",
                board::validate_terminal_addr(term)?
            ));
        }
        Some(None) => {
            cli.push("--clear-coordinator".into());
        }
        None => {}
    }
    cli.push(format!("--actor={}", actor_str(actor)));
    Ok(cli)
}

fn build_remote_spawn_coordinator_args(
    remote_ws_id: &str,
    tool: Option<&str>,
    machine_opt: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut cli = vec!["spawn-coordinator".into(), remote_ws_id.to_string()];
    if let Some(t) = tool.map(str::trim).filter(|x| !x.is_empty()) {
        cli.push(format!("--tool={}", validate_cli_id(t, "tool")?));
    }
    if let Some(m) = machine_opt.map(str::trim).filter(|x| !x.is_empty()) {
        cli.push(format!("--machine={}", machine::validate_machine_name(m)?));
    }
    Ok(cli)
}

fn build_remote_ask_args(
    remote_ws_id: &str,
    card_id: &str,
    question: &str,
    from_terminal: Option<&str>,
) -> Result<Vec<String>, String> {
    let safe_card = validate_cli_id(card_id, "card_id")?;
    let safe_question = validate_remote_text(question, "question")?;
    let mut cli = vec![
        "ask".into(),
        remote_ws_id.to_string(),
        safe_card,
        safe_question,
    ];
    if let Some(term) = from_terminal.map(str::trim).filter(|x| !x.is_empty()) {
        cli.push(format!("--from={}", board::validate_terminal_addr(term)?));
    }
    Ok(cli)
}

fn build_remote_reply_args(
    remote_ws_id: &str,
    card_id: &str,
    ask_id: &str,
    answer: &str,
    escalate_po: bool,
) -> Result<Vec<String>, String> {
    let safe_card = validate_cli_id(card_id, "card_id")?;
    let safe_ask = validate_cli_id(ask_id, "ask_id")?;
    let mut cli = vec![
        "reply".into(),
        remote_ws_id.to_string(),
        safe_card,
        safe_ask,
    ];
    let trimmed = answer.trim();
    if !trimmed.is_empty() {
        cli.push(validate_remote_text(trimmed, "answer")?);
    } else if !escalate_po {
        return Err("answer must not be empty".into());
    }
    if escalate_po {
        cli.push("--escalate".into());
    }
    Ok(cli)
}

fn build_remote_followup_args(
    remote_ws_id: &str,
    card_id: &str,
    feedback: &str,
    actor: Actor,
) -> Result<Vec<String>, String> {
    let safe_card = validate_cli_id(card_id, "card_id")?;
    let safe_feedback = validate_remote_text(feedback, "feedback")?;
    Ok(vec![
        "followup".into(),
        remote_ws_id.to_string(),
        safe_card,
        safe_feedback,
        format!("--actor={}", actor_str(actor)),
    ])
}

fn workspace_manifest(board: &BoardStore, local_ws_id: &str) -> Option<board::ProjectManifest> {
    let (_, local_root) = board.local_checkout_for_ws(local_ws_id)?;
    let text = std::fs::read_to_string(local_root.join(".flightdeck/project.json")).ok()?;
    serde_json::from_str::<board::ProjectManifest>(&text).ok()
}

fn send_to_worker_terminal(
    board: &BoardStore,
    local_ws_id: &str,
    terminal: &str,
    text: &str,
) -> Result<(), String> {
    let safe_term = board::validate_terminal_addr(terminal)?;
    let machine_cfg = machine::load_machine_from(board.machine_path());
    let target_machine = workspace_manifest(board, local_ws_id)
        .and_then(|m| m.autopilot_machine)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let messenger = HcCoordinatorMessenger::from_machine(&machine_cfg);
    messenger.send_message(target_machine.as_deref(), &safe_term, text)
}

fn spawn_coord_wake(board: &Arc<BoardStore>, local_ws_id: &str) {
    let Some(manifest) = workspace_manifest(board, local_ws_id) else {
        return;
    };
    if board::effective_orchestration_mode(&manifest) != OrchestrationMode::Coordinator {
        return;
    }
    if manifest
        .coordinator_terminal
        .as_deref()
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        return;
    }
    let bg_board = Arc::clone(board);
    let ws = local_ws_id.to_string();
    std::thread::spawn(move || {
        let cfg = machine::load_machine_from(bg_board.machine_path());
        let messenger = HcCoordinatorMessenger::from_machine(&cfg);
        let _ = bg_board.flush_coord_inbox(&ws, &messenger);
    });
}

fn spawn_remote_refresh(board: &Arc<BoardStore>) {
    let bg = Arc::clone(board);
    std::thread::spawn(move || {
        bg.refresh_remote_workspaces();
    });
}

fn proxy_remote_action(
    board: &Arc<BoardStore>,
    machine_name: &str,
    cli_args: &[String],
    refresh_after: bool,
) -> Value {
    match board::remote_board::proxy_remote_board_cli(machine_name, cli_args) {
        Ok(mut resp) => {
            if refresh_after {
                spawn_remote_refresh(board);
            }
            if let Some(obj) = resp.as_object_mut() {
                obj.entry("ok".to_string()).or_insert_with(|| json!(true));
                return resp;
            }
            json!({"ok": true, "result": resp})
        }
        Err(e) => json!({"ok": false, "error": e}),
    }
}

fn dispatch_act(
    runner: &Arc<Runner>,
    board: &Arc<BoardStore>,
    action: &str,
    args: &Value,
) -> Value {
    let s = |k: &str| args[k].as_str().unwrap_or("").to_string();
    match action {
        "run" => match runner.run_now(&s("slug")) {
            Ok(id) => json!({"ok": true, "run_id": id, "note": "Started routine"}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "stop" => match runner.stop_run(&s("slug"), &s("run_id")) {
            Ok(note) => json!({"ok": true, "note": note}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "answer" => match runner.answer_ask(
            &s("slug"),
            &s("run_id"),
            &s("choice"),
            args["note"].as_str(),
        ) {
            Ok(note) => json!({"ok": true, "note": note}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "pause" => match runner.toggle_pause(&s("slug"), args["paused"].as_bool()) {
            Ok(paused) => {
                json!({"ok": true, "paused": paused, "note": if paused { "Paused" } else { "Resumed" }})
            }
            Err(e) => json!({"ok": false, "error": e}),
        },
        "mark_read" => {
            runner.mark_read(args["slug"].as_str(), args["run_id"].as_str());
            json!({"ok": true})
        }
        "mark_all_read" => {
            runner.mark_read(None, None);
            json!({"ok": true})
        }
        "save" => match runner.save_routine(&s("slug"), &s("content")) {
            Ok(slug) => json!({"ok": true, "slug": slug, "note": format!("Saved {slug}.md")}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "delete" => match runner.delete_routine(&s("slug")) {
            Ok(()) => json!({"ok": true, "note": "Deleted routine"}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "create_template" => {
            let kind = args["template"].as_str().unwrap_or("t3-approval");
            let name = args["name"]
                .as_str()
                .filter(|x| !x.trim().is_empty())
                .unwrap_or("New routine");
            let cwd = args["cwd"].as_str().unwrap_or("~");
            let slug = args["slug"]
                .as_str()
                .filter(|x| !x.trim().is_empty())
                .unwrap_or(name);
            let content = routine::template_content(kind, name, cwd);
            match runner.save_routine(slug, &content) {
                Ok(saved) => {
                    json!({"ok": true, "slug": saved, "note": format!("Created {saved}.md")})
                }
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "open_worktree" => match runner.open_worktree(&s("slug"), &s("run_id")) {
            Ok(note) => json!({"ok": true, "note": note}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "discard_worktree" => match runner.discard_worktree(&s("slug"), &s("run_id")) {
            Ok(note) => json!({"ok": true, "note": note}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "read_output" => {
            let idx = args["step_index"].as_u64().unwrap_or(0) as usize;
            match runner.read_output(&s("slug"), &s("run_id"), idx) {
                Ok(text) => json!({"ok": true, "text": text}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "board.detect" => {
            let dir = s("dir");
            if dir.trim().is_empty() {
                return json!({"ok": false, "error": "dir is required"});
            }
            let report = board::detect_workspace(Path::new(dir.trim()));
            let report_val = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
            let mut out = report_val.clone();
            if let Some(obj) = out.as_object_mut() {
                obj.insert("ok".into(), json!(true));
                obj.insert("report".into(), report_val);
            }
            out
        }
        "board.schema" => json!({"ok": true, "schema": board::board_schema_json()}),
        "board.context" => match board.workspace_context_json(&s("workspace_id")) {
            Ok(context) => json!({"ok": true, "context": context}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "board.export" => match board.export_workspace_json(&s("workspace_id")) {
            Ok(export) => json!({"ok": true, "export": export}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "board.sync_state" => {
            let ws_opt = args["workspace_id"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty());
            if let Some(ws_id) = ws_opt {
                let target_ws = board
                    .local_checkout_for_ws(ws_id)
                    .map(|(local_id, _)| local_id)
                    .unwrap_or_else(|| ws_id.to_string());
                match board::state_sync::sync_workspace_state(board, &target_ws) {
                    Ok(report) => {
                        if report.pushed > 0 {
                            board::state_sync::poke_peer_machines(board, &report.workspace_id);
                        }
                        json!({
                            "ok": true,
                            "report": &report,
                            "pulled": report.pulled,
                            "pushed": report.pushed,
                            "conflicts_rebased": report.conflicts_rebased,
                            "note": &report.note,
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                }
            } else {
                let reports = board::state_sync::sync_all_state_repos(board);
                let mut total_pulled = 0usize;
                let mut total_pushed = 0usize;
                let mut total_conflicts = 0usize;
                let mut errors = 0usize;
                for rep in &reports {
                    total_pulled += rep.pulled;
                    total_pushed += rep.pushed;
                    total_conflicts += rep.conflicts_rebased;
                    if rep.status == "error" {
                        errors += 1;
                    }
                    if rep.pushed > 0 {
                        board::state_sync::poke_peer_machines(board, &rep.workspace_id);
                    }
                }
                let note = if reports.is_empty() {
                    "No workspaces configured with state_repo".into()
                } else if errors > 0 {
                    format!(
                        "Synced {} workspace(s) with {errors} error(s) ({total_pulled} pulled, {total_pushed} pushed)",
                        reports.len()
                    )
                } else if total_pulled == 0 && total_pushed == 0 {
                    format!("All {} workspace(s) up to date", reports.len())
                } else {
                    format!(
                        "Synced {} workspace(s) ({total_pulled} pulled, {total_pushed} pushed)",
                        reports.len()
                    )
                };
                json!({
                    "ok": true,
                    "reports": reports,
                    "pulled": total_pulled,
                    "pushed": total_pushed,
                    "conflicts_rebased": total_conflicts,
                    "note": note,
                })
            }
        }
        "board.init_demo" => match board.init_demo() {
            Ok(workspaces) => json!({
                "ok": true,
                "workspaces": workspaces,
                "note": format!("Loaded {} demo workspaces", workspaces.len()),
            }),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "board.clear_demo" => match board.clear_demo() {
            Ok(()) => json!({"ok": true, "note": "Cleared demo board"}),
            Err(e) => json!({"ok": false, "error": e}),
        },
        "board.patch_project" => {
            if args["patch"].is_null() {
                return json!({"ok": false, "error": "patch object is required"});
            }
            let ws_id = s("workspace_id");
            let actor = match parse_actor_arg(args) {
                Ok(a) => a,
                Err(e) => return json!({"ok": false, "error": e}),
            };
            let patch: ProjectPatch = match serde_json::from_value(args["patch"].clone()) {
                Ok(p) => p,
                Err(e) => return json!({"ok": false, "error": format!("invalid patch: {e}")}),
            };
            let dry_run = args["dry_run"].as_bool().unwrap_or(false);
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_patch_args(
                        &remote_ws_id,
                        &args["patch"],
                        dry_run,
                        actor,
                    ) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, !dry_run)
                }
                MutationTarget::Local {
                    ws_id: local_ws, ..
                } => match board.patch_project(&local_ws, patch, dry_run, actor) {
                    Ok(manifest) => {
                        if !dry_run
                            && let Some((_, root)) = board.local_checkout_for_ws(&local_ws)
                            && workspace_has_state_repo(board, &root)
                        {
                            spawn_state_sync(board, &local_ws, true);
                        }
                        json!({
                            "ok": true,
                            "manifest": manifest,
                            "dry_run": dry_run,
                            "note": if dry_run {
                                "Validated project patch (dry run)".into()
                            } else {
                                format!("Updated {}", manifest.name)
                            },
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.init" => {
            let dir = s("dir");
            if dir.trim().is_empty() {
                return json!({"ok": false, "error": "dir is required"});
            }
            let preset = args["preset"].as_str().unwrap_or("default");
            match board.init_and_register(
                Path::new(dir.trim()),
                preset,
                args["name"].as_str(),
                args["group"].as_str(),
            ) {
                Ok(manifest) => json!({
                    "ok": true,
                    "workspace_id": manifest.id,
                    "workspace": manifest,
                    "note": format!("Initialized {}", manifest.name),
                }),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "board.register" => {
            let dir = s("dir");
            if dir.trim().is_empty() {
                return json!({"ok": false, "error": "dir is required"});
            }
            match board.register_workspace(Path::new(dir.trim())) {
                Ok(entry) => json!({
                    "ok": true,
                    "workspace_id": entry.id,
                    "root": entry.root,
                    "note": format!("Registered {}", entry.id),
                }),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "board.register_remote" => {
            let machine_name = s("machine");
            let remote_ws_id = s("remote_ws_id");
            let remote_root = s("remote_root");
            let local_id = args["local_id"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty());
            match board.register_remote_workspace(
                &machine_name,
                &remote_ws_id,
                &remote_root,
                local_id,
            ) {
                Ok(entry) => {
                    spawn_remote_refresh(board);
                    let host = entry.machine.as_deref().unwrap_or(&machine_name);
                    json!({
                        "ok": true,
                        "workspace_id": entry.id,
                        "workspace": entry,
                        "note": format!("Bridged {} from {host}", entry.id),
                    })
                }
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "board.unregister" => {
            let ws_id = s("workspace_id");
            match board.unregister_workspace(&ws_id) {
                Ok(()) => json!({
                    "ok": true,
                    "workspace_id": ws_id,
                    "note": format!("Unregistered {ws_id}"),
                }),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "board.create_card" => {
            let ws_id = s("workspace_id");
            let title = s("title");
            let scopes = if args["scopes"].is_null() {
                Vec::new()
            } else {
                match serde_json::from_value::<Vec<String>>(args["scopes"].clone()) {
                    Ok(v) => v,
                    Err(e) => return json!({"ok": false, "error": format!("invalid scopes: {e}")}),
                }
            };
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_create_args(
                        &remote_ws_id,
                        &title,
                        args["col"].as_str(),
                        args["id"].as_str(),
                        &scopes,
                        args["body"].as_str(),
                    ) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.create_card(
                    &local_ws,
                    args["id"].as_str(),
                    &title,
                    args["col"].as_str(),
                    scopes,
                    args["body"].as_str(),
                ) {
                    Ok(card) => {
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        json!({
                            "ok": true,
                            "card_id": card.id,
                            "card": card,
                            "note": format!("Created {}", card.id),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.create_batch" => {
            let ws_id = s("workspace_id");
            if args["items"].is_null() {
                return json!({"ok": false, "error": "items array is required"});
            }
            let items: Vec<BatchCardInput> = match serde_json::from_value(args["items"].clone()) {
                Ok(v) => v,
                Err(e) => return json!({"ok": false, "error": format!("invalid items: {e}")}),
            };
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let payload = match serde_json::to_string(&items) {
                        Ok(p) => p,
                        Err(e) => {
                            return json!({"ok": false, "error": format!("failed to serialize items: {e}")});
                        }
                    };
                    let cli = vec!["batch".into(), remote_ws_id, payload];
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.create_cards_batch(&local_ws, items) {
                    Ok(cards) => {
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        let count = cards.len();
                        let noun = if count == 1 { "card" } else { "cards" };
                        json!({
                            "ok": true,
                            "cards": cards,
                            "count": count,
                            "note": format!("Created {count} {noun}"),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.report_result" => {
            let ws_id = s("workspace_id");
            let card_id = s("card_id");
            let evidence = if args["evidence"].is_null() {
                None
            } else {
                match serde_json::from_value::<Vec<EvidenceBadge>>(args["evidence"].clone()) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        return json!({"ok": false, "error": format!("invalid evidence: {e}")});
                    }
                }
            };
            let head_sha = args["head_sha"]
                .as_str()
                .or_else(|| args["sha"].as_str())
                .map(str::to_string);
            let summary_changed = args["summary_changed"]
                .as_str()
                .or_else(|| args["changed"].as_str())
                .map(str::to_string);
            let summary_verified = args["summary_verified"]
                .as_str()
                .or_else(|| args["verified"].as_str())
                .map(str::to_string);
            let summary_risk = args["summary_risk"]
                .as_str()
                .or_else(|| args["risk"].as_str())
                .map(str::to_string);
            let verdict = s("verdict");
            let report = WorkerReport {
                verdict: verdict.clone(),
                summary: args["summary"].as_str().map(str::to_string),
                head_sha,
                evidence,
                summary_changed,
                summary_verified,
                summary_risk,
            };
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_report_args(&remote_ws_id, &card_id, &report) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.report_worker_result(&local_ws, &card_id, report) {
                    Ok(card) => {
                        spawn_coord_wake(board, &local_ws);
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        json!({
                            "ok": true,
                            "card_id": card.id,
                            "col": card.col,
                            "card": card,
                            "note": format!("Reported {} for {} -> {}", verdict.trim(), card.id, card.col),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.set_mode" => {
            let ws_id = s("workspace_id");
            let mode = match OrchestrationMode::parse(&s("mode")) {
                Ok(m) => m,
                Err(e) => return json!({"ok": false, "error": e}),
            };
            let actor = match parse_actor_arg(args) {
                Ok(a) => a,
                Err(e) => return json!({"ok": false, "error": e}),
            };
            let coord_opt: Option<Option<String>> =
                if args["clear_coordinator"].as_bool() == Some(true) {
                    Some(None)
                } else if let Some(val) = args.get("coordinator_terminal") {
                    match val {
                        Value::Null => Some(None),
                        Value::String(raw) if raw.trim().is_empty() => Some(None),
                        Value::String(raw) => match board::validate_terminal_addr(raw) {
                            Ok(valid) => Some(Some(valid)),
                            Err(e) => return json!({"ok": false, "error": e}),
                        },
                        other => {
                            return json!({
                                "ok": false,
                                "error": format!("invalid coordinator_terminal {other}")
                            });
                        }
                    }
                } else {
                    None
                };
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    if actor != Actor::Human {
                        return json!({
                            "ok": false,
                            "error": "orchestration_mode can only be changed by a human"
                        });
                    }
                    let coord_ref = coord_opt.as_ref().map(|o| o.as_deref());
                    let cli = match build_remote_mode_args(&remote_ws_id, mode, coord_ref, actor) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => {
                    match board.set_orchestration_mode(&local_ws, mode, coord_opt.clone(), actor) {
                        Ok(manifest) => {
                            if has_state_repo {
                                spawn_state_sync(board, &local_ws, true);
                            } else if let Some((peer_machine, peer_ws_id)) =
                                remote_autopilot_peer(board, &local_ws)
                            {
                                let coord_ref = coord_opt.as_ref().map(|o| o.as_deref());
                                if let Ok(cli) =
                                    build_remote_mode_args(&peer_ws_id, mode, coord_ref, actor)
                                {
                                    std::thread::spawn(move || {
                                        let _ = board::remote_board::proxy_remote_board_cli(
                                            &peer_machine,
                                            &cli,
                                        );
                                    });
                                }
                            }
                            let eff_mode = board::effective_orchestration_mode(&manifest);
                            let note = match eff_mode {
                                OrchestrationMode::Observer => {
                                    format!("Mode: Observer for {}", manifest.name)
                                }
                                OrchestrationMode::Coordinator => {
                                    if let Some(ref term) = manifest.coordinator_terminal {
                                        format!("Mode: Coordinator ({term}) for {}", manifest.name)
                                    } else {
                                        format!("Mode: Coordinator for {}", manifest.name)
                                    }
                                }
                                OrchestrationMode::Autopilot => {
                                    format!("Mode: Autopilot for {}", manifest.name)
                                }
                            };
                            json!({
                                "ok": true,
                                "mode": eff_mode.as_str(),
                                "orchestration_mode": eff_mode.as_str(),
                                "autopilot": manifest.autopilot,
                                "coordinator_terminal": manifest.coordinator_terminal,
                                "manifest": manifest,
                                "note": note,
                            })
                        }
                        Err(e) => json!({"ok": false, "error": e}),
                    }
                }
            }
        }
        "board.spawn_coordinator" => {
            let ws_id = s("workspace_id");
            let tool = args["tool"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty());
            let requested_machine = args["machine"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty());
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_spawn_coordinator_args(
                        &remote_ws_id,
                        tool,
                        requested_machine,
                    ) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, false)
                }
                MutationTarget::Local {
                    ws_id: local_ws, ..
                } => match board.spawn_coordinator_plan(&local_ws, tool, requested_machine) {
                    Ok(plan) => {
                        let tool_name = plan
                            .argv
                            .first()
                            .map(String::as_str)
                            .unwrap_or("coordinator");
                        json!({
                            "ok": true,
                            "plan": &plan,
                            "run": &plan,
                            "note": format!("Prepared {tool_name} lead on {}", plan.machine),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.ask" => {
            let ws_id = s("workspace_id");
            let card_id = s("card_id");
            let question = s("question");
            let from_terminal = args["from_terminal"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty());
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_ask_args(
                        &remote_ws_id,
                        &card_id,
                        &question,
                        from_terminal,
                    ) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.ask_coordinator(&local_ws, &card_id, &question, from_terminal) {
                    Ok(ask) => {
                        spawn_coord_wake(board, &local_ws);
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        json!({
                            "ok": true,
                            "ask_id": ask.id,
                            "ask": ask,
                            "card_id": card_id,
                            "note": format!("Recorded question {} on {}", ask.id, card_id),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.reply" => {
            let ws_id = s("workspace_id");
            let card_id = s("card_id");
            let ask_id = s("ask_id");
            let answer = args["answer"].as_str().unwrap_or("");
            let escalate_po = args["escalate_po"].as_bool().unwrap_or(false);
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_reply_args(
                        &remote_ws_id,
                        &card_id,
                        &ask_id,
                        answer,
                        escalate_po,
                    ) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.reply_worker(&local_ws, &card_id, &ask_id, answer, escalate_po) {
                    Ok((card, terminal_opt)) => {
                        let msg_body = if answer.trim().is_empty() {
                            "Escalated to PO for decision"
                        } else {
                            answer.trim()
                        };
                        let mut delivered = false;
                        let mut delivery_error: Option<String> = None;
                        if let Some(ref term) = terminal_opt {
                            let msg = format!(
                                "[flightdeck] Reply ({}/{}): {msg_body}",
                                card.id,
                                ask_id.trim()
                            );
                            match send_to_worker_terminal(board, &local_ws, term, &msg) {
                                Ok(()) => delivered = true,
                                Err(e) => delivery_error = Some(e),
                            }
                        }
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        let note = if escalate_po {
                            format!("Escalated {} on {} to PO", ask_id.trim(), card.id)
                        } else if let Some(ref term) = terminal_opt {
                            if delivered {
                                format!("Replied to {} ({term})", card.id)
                            } else {
                                format!("Recorded reply for {} (could not reach {term})", card.id)
                            }
                        } else {
                            format!("Recorded reply for {}", card.id)
                        };
                        let mut out = json!({
                            "ok": true,
                            "card_id": card.id,
                            "card": card,
                            "terminal": terminal_opt,
                            "delivered": delivered,
                            "note": note,
                        });
                        if let Some(err) = delivery_error
                            && let Some(obj) = out.as_object_mut()
                        {
                            obj.insert("delivery_error".into(), json!(err));
                        }
                        out
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.followup" => {
            let ws_id = s("workspace_id");
            let card_id = s("card_id");
            let feedback = s("feedback");
            let actor = match parse_actor_arg(args) {
                Ok(a) => a,
                Err(e) => return json!({"ok": false, "error": e}),
            };
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli =
                        match build_remote_followup_args(&remote_ws_id, &card_id, &feedback, actor)
                        {
                            Ok(c) => c,
                            Err(e) => return json!({"ok": false, "error": e}),
                        };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.followup_worker(&local_ws, &card_id, &feedback, actor) {
                    Ok((card, terminal_opt)) => {
                        let mut delivered = false;
                        let mut delivery_error: Option<String> = None;
                        if let Some(ref term) = terminal_opt {
                            let msg = format!(
                                "[flightdeck] Follow-up ({}): {}",
                                card.id,
                                feedback.trim()
                            );
                            match send_to_worker_terminal(board, &local_ws, term, &msg) {
                                Ok(()) => delivered = true,
                                Err(e) => delivery_error = Some(e),
                            }
                        }
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        let note = if let Some(ref hold) = card.hold_reason {
                            format!("Held {} ({hold})", card.id)
                        } else if let Some(ref term) = terminal_opt {
                            if delivered {
                                format!("Sent follow-up for {} to {term}", card.id)
                            } else {
                                format!(
                                    "Recorded follow-up for {} (could not reach {term})",
                                    card.id
                                )
                            }
                        } else {
                            format!("Recorded follow-up for {} (no linked terminal)", card.id)
                        };
                        let mut out = json!({
                            "ok": true,
                            "card_id": card.id,
                            "card": card,
                            "terminal": terminal_opt,
                            "delivered": delivered,
                            "note": note,
                        });
                        if let Some(err) = delivery_error
                            && let Some(obj) = out.as_object_mut()
                        {
                            obj.insert("delivery_error".into(), json!(err));
                        }
                        out
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.inbox" => {
            let ws_id = s("workspace_id");
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = vec!["inbox".into(), remote_ws_id];
                    proxy_remote_action(board, &machine, &cli, false)
                }
                MutationTarget::Local {
                    ws_id: local_ws, ..
                } => match board.list_coord_inbox(&local_ws) {
                    Ok(events) => json!({
                        "ok": true,
                        "events": events,
                    }),
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.autopilot_set" => {
            let ws_id = s("workspace_id");
            let Some(enabled) = args["enabled"].as_bool() else {
                return json!({"ok": false, "error": "enabled boolean is required"});
            };
            let actor = match parse_actor_arg(args) {
                Ok(a) => a,
                Err(e) => return json!({"ok": false, "error": e}),
            };
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = vec![
                        "autopilot".into(),
                        remote_ws_id,
                        if enabled { "on" } else { "off" }.into(),
                        format!("--actor={}", actor_str(actor)),
                    ];
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.set_autopilot(&local_ws, enabled, actor) {
                    Ok(manifest) => {
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, true);
                        } else if let Some((peer_machine, peer_ws_id)) =
                            remote_autopilot_peer(board, &local_ws)
                        {
                            let cli = vec![
                                "autopilot".into(),
                                peer_ws_id,
                                if enabled { "on" } else { "off" }.into(),
                                format!("--actor={}", actor_str(actor)),
                            ];
                            std::thread::spawn(move || {
                                let _ = board::remote_board::proxy_remote_board_cli(
                                    &peer_machine,
                                    &cli,
                                );
                            });
                        }
                        let eff_mode = board::effective_orchestration_mode(&manifest);
                        json!({
                            "ok": true,
                            "mode": eff_mode.as_str(),
                            "orchestration_mode": eff_mode.as_str(),
                            "autopilot": manifest.autopilot,
                            "manifest": manifest,
                            "note": format!(
                                "Autopilot {} for {}",
                                if manifest.autopilot { "ON" } else { "OFF" },
                                manifest.name
                            ),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.autopilot_tick" => {
            let ws_id = args["workspace_id"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty());
            let dry_run = args["dry_run"].as_bool().unwrap_or(false);
            let local_ws_owned = if let Some(id) = ws_id {
                match resolve_mutation_target(board, id) {
                    MutationTarget::Remote {
                        machine,
                        remote_ws_id,
                    } => {
                        let mut cli = vec!["autopilot".into(), remote_ws_id, "tick".into()];
                        if dry_run {
                            cli.push("--dry-run".into());
                        }
                        return proxy_remote_action(board, &machine, &cli, !dry_run);
                    }
                    MutationTarget::Local {
                        ws_id: local_ws,
                        has_state_repo,
                    } => {
                        if let Some((peer_machine, peer_ws_id)) =
                            remote_autopilot_peer(board, &local_ws)
                        {
                            if has_state_repo {
                                let _ = board::state_sync::sync_workspace_state(board, &local_ws);
                                let _ = board::remote_board::proxy_remote_board_cli(
                                    &peer_machine,
                                    &["sync-state".into(), peer_ws_id.clone()],
                                );
                            }
                            let mut cli = vec!["autopilot".into(), peer_ws_id, "tick".into()];
                            if dry_run {
                                cli.push("--dry-run".into());
                            }
                            let resp = proxy_remote_action(board, &peer_machine, &cli, !dry_run);
                            if !dry_run && has_state_repo && resp["ok"] == true {
                                spawn_state_sync(board, &local_ws, false);
                            }
                            return resp;
                        }
                        Some(local_ws)
                    }
                }
            } else {
                None
            };
            let cfg = machine::load_machine_from(board.machine_path());
            let executor = HcDispatchExecutor::from_machine(&cfg);
            match board.autopilot_tick_with_executor(local_ws_owned.as_deref(), dry_run, &executor)
            {
                Ok(plans) => {
                    let total_dispatches: usize = plans.iter().map(|p| p.dispatches.len()).sum();
                    let total_timeouts: usize = plans.iter().map(|p| p.timeouts.len()).sum();
                    let prefix = if dry_run {
                        "Autopilot dry run"
                    } else {
                        "Autopilot tick"
                    };
                    let note = if total_dispatches == 0 && total_timeouts == 0 {
                        format!("{prefix}: nothing to dispatch")
                    } else if total_timeouts > 0 {
                        format!(
                            "{prefix}: {total_dispatches} dispatched, {total_timeouts} timed out"
                        )
                    } else {
                        let noun = if total_dispatches == 1 {
                            "task"
                        } else {
                            "tasks"
                        };
                        let verb = if dry_run { "planned" } else { "dispatched" };
                        format!("{prefix}: {total_dispatches} {noun} {verb}")
                    };
                    json!({
                        "ok": true,
                        "plans": plans,
                        "dry_run": dry_run,
                        "note": note,
                    })
                }
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "board.sync_gh" => {
            let ws_id = s("workspace_id");
            let dry_run = args["dry_run"].as_bool().unwrap_or(false);
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let mut cli = vec!["sync-gh".into(), remote_ws_id];
                    if dry_run {
                        cli.push("--dry-run".into());
                    }
                    proxy_remote_action(board, &machine, &cli, !dry_run)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.sync_workspace_gh(&local_ws, dry_run) {
                    Ok(report) => {
                        if !dry_run && has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        let label = if report.repo.is_empty() {
                            report.workspace_id.as_str()
                        } else {
                            report.repo.as_str()
                        };
                        let prefix = if dry_run { "GitHub dry run" } else { "Synced" };
                        let note = format!(
                            "{prefix} {label}: {} created, {} updated, {} skipped",
                            report.created.len(),
                            report.updated.len(),
                            report.skipped.len(),
                        );
                        json!({
                            "ok": true,
                            "report": report,
                            "dry_run": dry_run,
                            "note": note,
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.save_card" => {
            let ws_id = s("workspace_id");
            let card: Card = match serde_json::from_value(args["card"].clone()) {
                Ok(c) => c,
                Err(e) => return json!({"ok": false, "error": format!("invalid card: {e}")}),
            };
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote { machine, .. } => json!({
                    "ok": false,
                    "error": format!("workspace {ws_id:?} is on remote machine {machine:?}")
                }),
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.save_card(&local_ws, &card) {
                    Ok(()) => {
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        json!({
                            "ok": true,
                            "card_id": card.id,
                            "note": format!("Saved {}", card.id),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.move_card" => {
            let ws_id = s("workspace_id");
            let card_id = s("card_id");
            let to_col = s("to_col");
            let actor = match parse_actor_arg(args) {
                Ok(a) => a,
                Err(e) => return json!({"ok": false, "error": e}),
            };
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_move_args(&remote_ws_id, &card_id, &to_col, actor)
                    {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.move_card_as(&local_ws, &card_id, &to_col, actor) {
                    Ok(card) => {
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        json!({
                            "ok": true,
                            "card_id": card.id,
                            "col": card.col,
                            "card": card,
                            "note": format!("Moved {} -> {}", card.id, card.col),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.approve_card" => {
            let ws_id = s("workspace_id");
            let card_id = s("card_id");
            let actor = match parse_actor_arg(args) {
                Ok(a) => a,
                Err(e) => return json!({"ok": false, "error": e}),
            };
            let decisions = if args["decisions"].is_null() {
                HashMap::new()
            } else {
                match serde_json::from_value::<HashMap<String, usize>>(args["decisions"].clone()) {
                    Ok(m) => m,
                    Err(e) => {
                        return json!({"ok": false, "error": format!("invalid decisions: {e}")});
                    }
                }
            };
            let run_hook = args["run_hook"].as_bool().unwrap_or(false);
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_approve_args(
                        &remote_ws_id,
                        &card_id,
                        &decisions,
                        actor,
                        run_hook,
                    ) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board
                    .approve_card_with_hook(&local_ws, &card_id, decisions, actor, run_hook)
                {
                    Ok((card, hook_result)) => {
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        let note = match &hook_result {
                            Some(hr) => {
                                format!("Approved {} -> {} ({})", card.id, card.col, hr.summary)
                            }
                            None => format!("Approved {} -> {}", card.id, card.col),
                        };
                        let mut out = json!({
                            "ok": true,
                            "card_id": card.id,
                            "col": card.col,
                            "card": card,
                            "note": note,
                        });
                        if let Some(hr) = hook_result
                            && let Some(obj) = out.as_object_mut()
                        {
                            obj.insert(
                                "hook_result".into(),
                                serde_json::to_value(hr).unwrap_or(Value::Null),
                            );
                        }
                        out
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.bounce_card" => {
            let ws_id = s("workspace_id");
            let card_id = s("card_id");
            let note = args["note"].as_str();
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_bounce_args(&remote_ws_id, &card_id, note) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.bounce_card(&local_ws, &card_id, note) {
                    Ok(card) => {
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        json!({
                            "ok": true,
                            "card_id": card.id,
                            "col": card.col,
                            "attempt_epoch": card.attempt_epoch,
                            "card": card,
                            "note": format!("Bounced {} -> {} (epoch {})", card.id, card.col, card.attempt_epoch),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.revalidate_card" => {
            let ws_id = s("workspace_id");
            let card_id = s("card_id");
            let evidence = if args["evidence"].is_null() {
                None
            } else {
                match serde_json::from_value::<Vec<EvidenceBadge>>(args["evidence"].clone()) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        return json!({"ok": false, "error": format!("invalid evidence: {e}")});
                    }
                }
            };
            let head_sha = args["head_sha"].as_str().or_else(|| args["sha"].as_str());
            let summary = args["summary"].as_str();
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_revalidate_args(
                        &remote_ws_id,
                        &card_id,
                        head_sha,
                        evidence.as_deref(),
                        summary,
                    ) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board
                    .revalidate_card_opt(&local_ws, &card_id, head_sha, evidence, summary)
                {
                    Ok(card) => {
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        json!({
                            "ok": true,
                            "card_id": card.id,
                            "head_sha": card.head_sha,
                            "card": card,
                            "note": format!("Revalidated {}", card.id),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.resume_card" => {
            let ws_id = s("workspace_id");
            let card_id = s("card_id");
            let actor = match parse_actor_arg(args) {
                Ok(a) => a,
                Err(e) => return json!({"ok": false, "error": e}),
            };
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_resume_args(&remote_ws_id, &card_id, actor) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.resume_card(&local_ws, &card_id, actor) {
                    Ok(card) => {
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        json!({
                            "ok": true,
                            "card_id": card.id,
                            "card": card,
                            "note": format!("Resumed {}", card.id),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.delete_card" => {
            let ws_id = s("workspace_id");
            let card_id = s("card_id");
            let actor = match parse_actor_arg(args) {
                Ok(a) => a,
                Err(e) => return json!({"ok": false, "error": e}),
            };
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_delete_args(&remote_ws_id, &card_id, actor) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.delete_card(&local_ws, &card_id, actor) {
                    Ok(()) => {
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, true);
                        }
                        json!({
                            "ok": true,
                            "card_id": card_id,
                            "note": format!("Deleted {card_id}"),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.prepare_run" => {
            let ws_id = s("workspace_id");
            let card_id = s("card_id");
            let tool = args["tool"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .unwrap_or("claude");
            let requested_machine = args["machine"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty());
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.prepare_run_agent(&local_ws, &card_id, tool, requested_machine) {
                    Ok((card, plan)) => {
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        json!({
                            "ok": true,
                            "card_id": card.id,
                            "card": card,
                            "run": &plan,
                            "plan": &plan,
                            "note": format!("Prepared {tool} on {}", plan.machine),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let machine_cfg = machine::load_machine_from(board.machine_path());
                    let wants_local = requested_machine
                        .is_none_or(|m| m == machine_cfg.machine_id || m == machine_cfg.hc_name);
                    if wants_local
                        && let Some((local_ws, _)) = board.local_checkout_for_ws(&ws_id)
                        && let Ok((card, plan)) =
                            board.prepare_run_agent(&local_ws, &card_id, tool, requested_machine)
                    {
                        return json!({
                            "ok": true,
                            "card_id": card.id,
                            "card": card,
                            "run": &plan,
                            "plan": &plan,
                            "note": format!("Prepared {tool} on {}", plan.machine),
                        });
                    }
                    let cli = match build_remote_run_args(
                        &remote_ws_id,
                        &card_id,
                        tool,
                        requested_machine,
                    ) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
            }
        }
        "board.link_terminal" => {
            let ws_id = s("workspace_id");
            let card_id = s("card_id");
            let terminal = s("terminal");
            let track_label = args["track_label"].as_str();
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_link_terminal_args(
                        &remote_ws_id,
                        &card_id,
                        &terminal,
                        track_label,
                    ) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, true)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.link_terminal(&local_ws, &card_id, &terminal, track_label) {
                    Ok(card) => {
                        if has_state_repo {
                            spawn_state_sync(board, &local_ws, false);
                        }
                        json!({
                            "ok": true,
                            "card_id": card.id,
                            "card": card,
                            "note": format!("Linked terminal to {}", card.id),
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.save_columns" => {
            let ws_id = s("workspace_id");
            let actor = match parse_actor_arg(args) {
                Ok(a) => a,
                Err(e) => return json!({"ok": false, "error": e}),
            };
            let columns: Vec<ColumnDef> = match serde_json::from_value(args["columns"].clone()) {
                Ok(c) => c,
                Err(e) => return json!({"ok": false, "error": format!("invalid columns: {e}")}),
            };
            let dry_run = args["dry_run"].as_bool().unwrap_or(false);
            match resolve_mutation_target(board, &ws_id) {
                MutationTarget::Remote {
                    machine,
                    remote_ws_id,
                } => {
                    let cli = match build_remote_columns_set_args(
                        &remote_ws_id,
                        &columns,
                        dry_run,
                        actor,
                    ) {
                        Ok(c) => c,
                        Err(e) => return json!({"ok": false, "error": e}),
                    };
                    proxy_remote_action(board, &machine, &cli, !dry_run)
                }
                MutationTarget::Local {
                    ws_id: local_ws,
                    has_state_repo,
                } => match board.save_columns_checked(&local_ws, columns, dry_run, actor) {
                    Ok(cols) => {
                        if !dry_run && has_state_repo {
                            spawn_state_sync(board, &local_ws, true);
                        }
                        json!({
                            "ok": true,
                            "columns": cols,
                            "dry_run": dry_run,
                            "note": if dry_run {
                                format!("Validated {} columns (dry run)", cols.len())
                            } else {
                                format!("Saved {} columns", cols.len())
                            },
                        })
                    }
                    Err(e) => json!({"ok": false, "error": e}),
                },
            }
        }
        "board.save_machine" => {
            if args["machine"].is_null() {
                return json!({"ok": false, "error": "machine config is required"});
            }
            let cfg: MachineConfig = match serde_json::from_value(args["machine"].clone()) {
                Ok(c) => c,
                Err(e) => return json!({"ok": false, "error": format!("invalid machine: {e}")}),
            };
            match board.save_machine(cfg) {
                Ok(saved) => json!({
                    "ok": true,
                    "machine": saved,
                    "note": format!("Saved machine {}", saved.machine_id),
                }),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "board.scan_overlaps" => match board.scan_overlaps(&s("workspace_id")) {
            Ok(overlaps) => {
                let count = overlaps.len();
                let note = if count == 0 {
                    "No file overlaps found".into()
                } else {
                    format!("Found {count} file overlap(s)")
                };
                json!({"ok": true, "overlaps": overlaps, "count": count, "note": note})
            }
            Err(e) => json!({"ok": false, "error": e}),
        },
        other => json!({"ok": false, "error": format!("unknown action {other:?}")}),
    }
}

/// Sends a one-shot request to the running hub over its Unix socket.
pub fn request_unix(req: &Value) -> Result<Value, String> {
    let mut stream = UnixStream::connect(paths::hub_sock())
        .map_err(|e| format!("flightdeck hub not running: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    write_line(&mut stream, req).map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    serde_json::from_str(line.trim()).map_err(|e| format!("invalid hub response: {e}"))
}

/// Ensures the hub is running (spawning it detached if needed) and returns `hub.json`.
pub fn hub_start() -> Result<Value, String> {
    let _ = std::fs::remove_file(paths::hub_stopped());
    if request_unix(&json!({"op": "ping"})).is_ok()
        && let Some(info) = paths::load_json(&paths::hub_json())
    {
        return Ok(info);
    }

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let log_path = paths::hub_log();
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| e.to_string())?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;

    let mut cmd = Command::new(&exe);
    cmd.arg("hub")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: libc::setsid is async-signal-safe per POSIX, so calling it in pre_exec between fork and exec is sound.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    cmd.spawn()
        .map_err(|e| format!("could not start flightdeck hub: {e}"))?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(6) {
        if request_unix(&json!({"op": "ping"})).is_ok()
            && let Some(info) = paths::load_json(&paths::hub_json())
        {
            return Ok(info);
        }
        std::thread::sleep(Duration::from_millis(60));
    }
    Err(format!(
        "flightdeck hub did not answer in time (check {})",
        log_path.display()
    ))
}

/// Stops the running hub and writes the `hub.stopped` marker.
pub fn hub_stop() {
    let _ = paths::write_atomic(&paths::hub_stopped(), b"");
    if let Some(info) = paths::load_json(&paths::hub_json())
        && let Some(pid) = info["pid"].as_u64()
        && is_flightdeck_hub(pid)
    {
        #[cfg(unix)]
        // SAFETY: sends SIGTERM only to our verified flightdeck hub PID.
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            #[cfg(unix)]
            let alive = unsafe { libc::kill(pid as i32, 0) == 0 };
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = std::fs::remove_file(paths::hub_sock());
}

fn is_flightdeck_hub(pid: u64) -> bool {
    let out = Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output();
    out.is_ok_and(|o| {
        String::from_utf8_lossy(&o.stdout)
            .trim_end()
            .ends_with("flightdeck hub")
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
        let dir =
            std::env::temp_dir().join(format!("flightdeck-srv-{label}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_hub(root: &Path) -> (Arc<Runner>, Arc<BoardStore>, Arc<HubNotifier>) {
        let notifier = HubNotifier::new();
        let runner = Runner::new(
            root.join("routines"),
            root.join("runs"),
            root.join("worktrees"),
        );
        let bn = Arc::clone(&notifier);
        let board = BoardStore::new(
            root.join("workspaces.json"),
            root.join("machine.json"),
            Arc::new(move || bn.signal()),
        );
        (runner, board, notifier)
    }

    #[test]
    fn dispatch_board_lifecycle_end_to_end() {
        let root = temp_dir("dispatch");
        let ws_dir = root.join("bfg");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let (runner, board, _notifier) = test_hub(&root);

        let init_resp = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.init",
                "args": {
                    "dir": ws_dir.to_string_lossy(),
                    "preset": "bfg-strict",
                    "name": "BFG",
                    "group": "Company"
                }
            }),
        );
        assert_eq!(init_resp["ok"], true, "init failed: {init_resp}");
        assert_eq!(init_resp["workspace_id"], "bfg");

        let create_resp = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.create_card",
                "args": {
                    "workspace_id": "bfg",
                    "id": "C-11",
                    "title": "Risk margin engine",
                    "col": "lead_merge",
                    "scopes": ["api", "web"],
                    "body": "Compute cross-margin\nAdd overflow guard"
                }
            }),
        );
        assert_eq!(create_resp["ok"], true, "create failed: {create_resp}");
        assert_eq!(create_resp["card_id"], "C-11");
        assert_eq!(create_resp["card"]["brief"].as_array().unwrap().len(), 2);

        let state_resp = dispatch(&runner, &board, &json!({"op": "state"}));
        assert_eq!(state_resp["ok"], true);
        assert!(state_resp["value"]["tiles"].is_object());
        assert_eq!(
            state_resp["board"]["all_gates"].as_array().unwrap().len(),
            1
        );

        let bounce_resp = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.bounce_card",
                "args": {
                    "workspace_id": "bfg",
                    "card_id": "C-11",
                    "note": "Need unit test for negative balance"
                }
            }),
        );
        assert_eq!(bounce_resp["ok"], true, "bounce failed: {bounce_resp}");
        assert_eq!(bounce_resp["col"], "build");
        assert_eq!(bounce_resp["attempt_epoch"], 2);

        let move_resp = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.move_card",
                "args": {"workspace_id": "bfg", "card_id": "C-11", "to_col": "lead_merge"}
            }),
        );
        assert_eq!(move_resp["ok"], true);

        let stale_approve = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.approve_card",
                "args": {"workspace_id": "bfg", "card_id": "C-11"}
            }),
        );
        assert_eq!(stale_approve["ok"], false);
        assert!(
            stale_approve["error"]
                .as_str()
                .unwrap_or("")
                .contains("stale")
        );

        let reval_resp = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.revalidate_card",
                "args": {
                    "workspace_id": "bfg",
                    "card_id": "C-11",
                    "sha": "deadbeef",
                    "evidence": [{"text": "cargo test 21/21", "ok": true}]
                }
            }),
        );
        assert_eq!(reval_resp["ok"], true, "revalidate failed: {reval_resp}");

        let approve_resp = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.approve_card",
                "args": {"workspace_id": "bfg", "card_id": "C-11"}
            }),
        );
        assert_eq!(approve_resp["ok"], true, "approve failed: {approve_resp}");
        assert_eq!(approve_resp["col"], "done");

        let board_state = dispatch(&runner, &board, &json!({"op": "board_state"}));
        assert_eq!(board_state["ok"], true);
        assert!(
            board_state["value"]["all_gates"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let cards = board_state["value"]["workspaces"][0]["cards"]
            .as_array()
            .unwrap();
        let c11 = cards.iter().find(|c| c["id"] == "C-11").unwrap();
        assert_eq!(c11["col"], "done");
        assert_eq!(c11["head_sha"], "deadbeef");
        assert_eq!(c11["stale_evidence"], false);

        let po_create = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.create_card",
                "args": {
                    "workspace_id": "bfg",
                    "title": "Pick settlement currency",
                    "col": "po_gate"
                }
            }),
        );
        assert_eq!(po_create["ok"], true);
        let mut po_card = po_create["card"].clone();
        po_card["decisions"] = json!([{
            "id": "OD-1",
            "title": "Currency",
            "options": [{"title": "USD", "desc": ""}, {"title": "EUR", "desc": ""}],
            "picked": null
        }]);
        let save_card_resp = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.save_card",
                "args": {"workspace_id": "bfg", "card": po_card}
            }),
        );
        assert_eq!(save_card_resp["ok"], true);
        let po_id = po_create["card_id"].as_str().unwrap();
        let po_approve = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.approve_card",
                "args": {
                    "workspace_id": "bfg",
                    "card_id": po_id,
                    "decisions": {"OD-1": 1}
                }
            }),
        );
        assert_eq!(po_approve["ok"], true, "po approve failed: {po_approve}");
        assert_eq!(po_approve["col"], "build");

        let save_cols = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.save_columns",
                "args": {
                    "workspace_id": "bfg",
                    "columns": [
                        {"id": "todo", "name": "Todo", "kind": "queue"},
                        {"id": "done", "name": "Done", "kind": "done"}
                    ]
                }
            }),
        );
        assert_eq!(save_cols["ok"], true);

        let save_mach = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.save_machine",
                "args": {"machine": {"machine_id": "pc-wire", "max_swarms": 4}}
            }),
        );
        assert_eq!(save_mach["ok"], true);
        assert_eq!(save_mach["machine"]["machine_id"], "pc-wire");

        let scan = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.scan_overlaps",
                "args": {"workspace_id": "bfg"}
            }),
        );
        assert_eq!(scan["ok"], true);
        assert_eq!(scan["count"], 0);

        let unreg = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.unregister",
                "args": {"workspace_id": "bfg"}
            }),
        );
        assert_eq!(unreg["ok"], true);

        let reg = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.register",
                "args": {"dir": ws_dir.to_string_lossy()}
            }),
        );
        assert_eq!(reg["ok"], true);
        assert_eq!(reg["workspace_id"], "bfg");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn serve_subscribe_pushes_both_views_and_wakes_on_board_change() {
        let root = temp_dir("subscribe");
        let ws_dir = root.join("shopms");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let (runner, board, notifier) = test_hub(&root);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let r_srv = Arc::clone(&runner);
        let b_srv = Arc::clone(&board);
        let n_srv = Arc::clone(&notifier);
        let srv_handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            serve_subscribe(
                &mut stream,
                &r_srv,
                &b_srv,
                &n_srv,
                Duration::from_millis(80),
            );
        });

        let client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(client);

        let mut line1 = String::new();
        reader.read_line(&mut line1).unwrap();
        let msg1: Value = serde_json::from_str(line1.trim()).unwrap();
        assert_eq!(msg1["view"], "routines");

        let mut line2 = String::new();
        reader.read_line(&mut line2).unwrap();
        let msg2: Value = serde_json::from_str(line2.trim()).unwrap();
        assert_eq!(msg2["view"], "board");
        assert!(msg2["value"]["workspaces"].as_array().unwrap().is_empty());

        let started = Instant::now();
        let init = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.init",
                "args": {"dir": ws_dir.to_string_lossy(), "preset": "shopms-trunk"}
            }),
        );
        assert_eq!(init["ok"], true);

        let mut line3 = String::new();
        loop {
            line3.clear();
            reader.read_line(&mut line3).unwrap();
            if !line3.trim().is_empty() {
                break;
            }
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        let msg3: Value = serde_json::from_str(line3.trim()).unwrap();
        assert_eq!(msg3["view"], "board");
        assert_eq!(msg3["value"]["workspaces"].as_array().unwrap().len(), 1);

        drop(reader);
        let _ = srv_handle.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_detect_schema_and_scoped_context_no_secret_leak() {
        let root = temp_dir("detect-ctx");
        let alpha_dir = root.join("alpha");
        let beta_dir = root.join("beta");
        std::fs::create_dir_all(&alpha_dir).unwrap();
        std::fs::create_dir_all(&beta_dir).unwrap();

        let (runner, board, _notifier) = test_hub(&root);

        let save_mach = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.save_machine",
                "args": {
                    "machine": {
                        "machine_id": "mac-studio",
                        "hc_name": "mac",
                        "max_swarms": 4,
                        "profiles": {
                            "prod": {
                                "ssh_key": "/keys/secret_prod_ed25519",
                                "env": {"GITHUB_TOKEN": "ghp_super_secret_token_999"}
                            }
                        }
                    }
                }
            }),
        );
        assert_eq!(save_mach["ok"], true);

        let detect_missing = dispatch(
            &runner,
            &board,
            &json!({"op": "act", "action": "board.detect", "args": {}}),
        );
        assert_eq!(detect_missing["ok"], false);

        let detect_before = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.detect",
                "args": {"dir": alpha_dir.to_string_lossy()}
            }),
        );
        assert_eq!(detect_before["ok"], true);
        assert_eq!(detect_before["exists"], true);
        assert_eq!(detect_before["has_board"], false);
        assert_eq!(detect_before["report"]["has_board"], false);
        assert_eq!(detect_before["report"]["suggested_preset"], "simple");

        let schema = dispatch(
            &runner,
            &board,
            &json!({"op": "act", "action": "board.schema", "args": {}}),
        );
        assert_eq!(schema["ok"], true);
        assert_eq!(schema["schema"]["version"], "0.4");
        assert_eq!(schema["schema"]["bounds"]["min_columns"], 2);
        assert!(
            schema["schema"]["ai_allowed_actions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "board.patch_project")
        );

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.init",
                    "args": {"dir": alpha_dir.to_string_lossy(), "preset": "simple", "name": "Alpha"}
                }),
            )["ok"],
            true
        );
        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.init",
                    "args": {"dir": beta_dir.to_string_lossy(), "preset": "simple", "name": "Beta"}
                }),
            )["ok"],
            true
        );
        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.create_card",
                    "args": {"workspace_id": "alpha", "id": "A-1", "title": "Alpha task"}
                }),
            )["ok"],
            true
        );
        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.create_card",
                    "args": {"workspace_id": "beta", "id": "B-9", "title": "Secret Beta Card"}
                }),
            )["ok"],
            true
        );

        let detect_after = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.detect",
                "args": {"dir": alpha_dir.to_string_lossy()}
            }),
        );
        assert_eq!(detect_after["ok"], true);
        assert_eq!(detect_after["has_board"], true);
        assert_eq!(detect_after["report"]["has_board"], true);

        let ctx_resp = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.context",
                "args": {"workspace_id": "alpha"}
            }),
        );
        assert_eq!(ctx_resp["ok"], true, "context failed: {ctx_resp}");
        assert_eq!(ctx_resp["context"]["manifest"]["id"], "alpha");
        assert_eq!(ctx_resp["context"]["machine"]["machine_id"], "mac-studio");
        assert_eq!(ctx_resp["context"]["cards"].as_array().unwrap().len(), 1);
        let serialized = serde_json::to_string(&ctx_resp).unwrap();
        assert!(!serialized.contains("Secret Beta Card"));
        assert!(!serialized.contains("\"beta\""));
        assert!(!serialized.contains("ghp_super_secret_token_999"));
        assert!(!serialized.contains("secret_prod_ed25519"));
        assert!(!serialized.contains("\"profiles\""));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_patch_project_and_save_columns_dry_run_and_bounds() {
        let root = temp_dir("patch-cols");
        let ws_dir = root.join("proj");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let (runner, board, _notifier) = test_hub(&root);

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.init",
                    "args": {"dir": ws_dir.to_string_lossy(), "preset": "simple", "name": "Proj"}
                }),
            )["ok"],
            true
        );

        let dry_patch = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.patch_project",
                "args": {
                    "workspace_id": "proj",
                    "dry_run": true,
                    "patch": {"name": "Preview Name", "max_attempts": 5}
                }
            }),
        );
        assert_eq!(dry_patch["ok"], true, "dry patch failed: {dry_patch}");
        assert_eq!(dry_patch["dry_run"], true);
        assert_eq!(dry_patch["manifest"]["name"], "Preview Name");
        assert_eq!(dry_patch["manifest"]["max_attempts"], 5);

        let ctx_unchanged = dispatch(
            &runner,
            &board,
            &json!({"op": "act", "action": "board.context", "args": {"workspace_id": "proj"}}),
        );
        assert_eq!(ctx_unchanged["context"]["manifest"]["name"], "Proj");
        assert_eq!(ctx_unchanged["context"]["manifest"]["max_attempts"], 3);

        for bad_patch in [
            json!({"id": "hijacked"}),
            json!({"profile": "prod"}),
            json!({"unknown_key": true}),
            json!({"max_attempts": 99}),
        ] {
            let resp = dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.patch_project",
                    "args": {"workspace_id": "proj", "patch": bad_patch}
                }),
            );
            assert_eq!(resp["ok"], false, "expected rejection for {bad_patch}");
        }

        let live_patch = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.patch_project",
                "args": {
                    "workspace_id": "proj",
                    "patch": {"name": "Updated Proj", "max_attempts": 4, "scopes": ["api", "web"]}
                }
            }),
        );
        assert_eq!(live_patch["ok"], true);
        assert_eq!(live_patch["dry_run"], false);
        assert_eq!(live_patch["manifest"]["name"], "Updated Proj");
        assert_eq!(live_patch["manifest"]["max_attempts"], 4);

        let dry_cols = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.save_columns",
                "args": {
                    "workspace_id": "proj",
                    "dry_run": true,
                    "columns": [
                        {"id": "todo", "name": "Todo", "kind": "queue"},
                        {"id": "work", "name": "Work", "kind": "active"},
                        {"id": "done", "name": "Done", "kind": "done"}
                    ]
                }
            }),
        );
        assert_eq!(dry_cols["ok"], true);
        assert_eq!(dry_cols["dry_run"], true);
        assert_eq!(dry_cols["columns"].as_array().unwrap().len(), 3);

        let ctx_cols = dispatch(
            &runner,
            &board,
            &json!({"op": "act", "action": "board.context", "args": {"workspace_id": "proj"}}),
        );
        assert_eq!(ctx_cols["context"]["columns"].as_array().unwrap().len(), 4);

        let too_few = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.save_columns",
                "args": {
                    "workspace_id": "proj",
                    "columns": [{"id": "todo", "name": "Todo", "kind": "queue"}]
                }
            }),
        );
        assert_eq!(too_few["ok"], false);

        let missing_done = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.save_columns",
                "args": {
                    "workspace_id": "proj",
                    "columns": [
                        {"id": "todo", "name": "Todo", "kind": "queue"},
                        {"id": "work", "name": "Work", "kind": "active"}
                    ]
                }
            }),
        );
        assert_eq!(missing_done["ok"], false);

        let self_ref = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.save_columns",
                "args": {
                    "workspace_id": "proj",
                    "columns": [
                        {"id": "todo", "name": "Todo", "kind": "queue"},
                        {"id": "gate", "name": "Gate", "kind": "gate", "approve_to": "gate"},
                        {"id": "done", "name": "Done", "kind": "done"}
                    ]
                }
            }),
        );
        assert_eq!(self_ref["ok"], false);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_actor_guardrails_block_agents_on_human_gates() {
        let root = temp_dir("actor-gates");
        let ws_dir = root.join("acme");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let (runner, board, _notifier) = test_hub(&root);

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.init",
                    "args": {"dir": ws_dir.to_string_lossy(), "preset": "multi-repo-pr"}
                }),
            )["ok"],
            true
        );
        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.create_card",
                    "args": {"workspace_id": "acme", "id": "C-1", "title": "Auth flow", "col": "build"}
                }),
            )["ok"],
            true
        );
        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.create_card",
                    "args": {"workspace_id": "acme", "id": "C-2", "title": "Skip test", "col": "build"}
                }),
            )["ok"],
            true
        );

        let enter_gate = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.move_card",
                "args": {"workspace_id": "acme", "card_id": "C-1", "to_col": "lead_merge", "actor": "agent"}
            }),
        );
        assert_eq!(
            enter_gate["ok"], true,
            "entering gate should succeed: {enter_gate}"
        );

        let agent_approve = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.approve_card",
                "args": {"workspace_id": "acme", "card_id": "C-1", "actor": "agent"}
            }),
        );
        assert_eq!(agent_approve["ok"], false);
        assert!(
            agent_approve["error"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains("human")
        );

        let agent_exit_gate = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.move_card",
                "args": {"workspace_id": "acme", "card_id": "C-1", "to_col": "done", "actor": "agent"}
            }),
        );
        assert_eq!(agent_exit_gate["ok"], false);

        let agent_skip_gate = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.move_card",
                "args": {"workspace_id": "acme", "card_id": "C-2", "to_col": "done", "actor": "agent"}
            }),
        );
        assert_eq!(agent_skip_gate["ok"], false);

        let bad_actor = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.approve_card",
                "args": {"workspace_id": "acme", "card_id": "C-1", "actor": 42}
            }),
        );
        assert_eq!(bad_actor["ok"], false);

        let mut spoofed_card = enter_gate["card"].clone();
        spoofed_card["col"] = json!("done");
        let save_col_spoof = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.save_card",
                "args": {"workspace_id": "acme", "card": spoofed_card}
            }),
        );
        assert_eq!(save_col_spoof["ok"], false);

        let agent_weaken_gate = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.save_columns",
                "args": {
                    "workspace_id": "acme",
                    "actor": "agent",
                    "columns": [
                        {"id": "todo", "name": "Todo", "kind": "queue"},
                        {"id": "build", "name": "Build", "kind": "active"},
                        {"id": "lead_merge", "name": "Lead Merge", "kind": "active"},
                        {"id": "done", "name": "Done", "kind": "done"}
                    ]
                }
            }),
        );
        assert_eq!(agent_weaken_gate["ok"], false);

        let agent_raise_attempts = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.patch_project",
                "args": {
                    "workspace_id": "acme",
                    "actor": "agent",
                    "patch": {"max_attempts": 10}
                }
            }),
        );
        assert_eq!(agent_raise_attempts["ok"], false);

        let human_approve = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.approve_card",
                "args": {"workspace_id": "acme", "card_id": "C-1", "actor": "human"}
            }),
        );
        assert_eq!(
            human_approve["ok"], true,
            "human approve failed: {human_approve}"
        );
        assert_eq!(human_approve["col"], "done");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_revalidate_resume_prepare_run_and_link_terminal() {
        let root = temp_dir("run-reval");
        let ws_dir = root.join("ops");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let (runner, board, _notifier) = test_hub(&root);

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.init",
                    "args": {"dir": ws_dir.to_string_lossy(), "preset": "multi-repo-pr"}
                }),
            )["ok"],
            true
        );
        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.patch_project",
                    "args": {"workspace_id": "ops", "patch": {"max_attempts": 2}}
                }),
            )["ok"],
            true
        );
        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.create_card",
                    "args": {"workspace_id": "ops", "id": "T-1", "title": "Billing webhook"}
                }),
            )["ok"],
            true
        );

        let run_resp = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.prepare_run",
                "args": {"workspace_id": "ops", "card_id": "T-1", "tool": "claude"}
            }),
        );
        assert_eq!(run_resp["ok"], true, "prepare_run failed: {run_resp}");
        assert_eq!(run_resp["card"]["col"], "todo");
        assert_eq!(run_resp["run"]["argv"][0], "claude");
        assert_eq!(run_resp["plan"]["tab_name"], run_resp["run"]["tab_name"]);
        assert!(!run_resp["plan"]["prompt"].as_str().unwrap_or("").is_empty());

        let link_resp = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.link_terminal",
                "args": {"workspace_id": "ops", "card_id": "T-1", "terminal": "local:t77"}
            }),
        );
        assert_eq!(link_resp["ok"], true, "link_terminal failed: {link_resp}");
        assert_eq!(link_resp["card"]["tracks"][0]["terminal"], "local:t77");

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.move_card",
                    "args": {"workspace_id": "ops", "card_id": "T-1", "to_col": "review"}
                }),
            )["ok"],
            true
        );
        let same_model_blocked = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.prepare_run",
                "args": {"workspace_id": "ops", "card_id": "T-1", "tool": "claude"}
            }),
        );
        assert_eq!(same_model_blocked["ok"], false);

        let cross_model_ok = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.prepare_run",
                "args": {"workspace_id": "ops", "card_id": "T-1", "tool": "codex"}
            }),
        );
        assert_eq!(cross_model_ok["ok"], true);
        assert_eq!(cross_model_ok["run"]["argv"][0], "codex");

        let bounced = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.bounce_card",
                "args": {"workspace_id": "ops", "card_id": "T-1", "note": "Handle duplicate event"}
            }),
        );
        assert_eq!(bounced["ok"], true);
        assert_eq!(bounced["card"]["stale_evidence"], true);
        assert!(bounced["card"]["hold_reason"].is_string());

        let bare_reval = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.revalidate_card",
                "args": {"workspace_id": "ops", "card_id": "T-1"}
            }),
        );
        assert_eq!(bare_reval["ok"], false);

        let reval_opt = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.revalidate_card",
                "args": {
                    "workspace_id": "ops",
                    "card_id": "T-1",
                    "head_sha": "abc1234",
                    "summary": "All webhook tests passed"
                }
            }),
        );
        assert_eq!(reval_opt["ok"], true, "revalidate failed: {reval_opt}");
        assert_eq!(reval_opt["card"]["stale_evidence"], false);
        assert_eq!(reval_opt["head_sha"], "abc1234");

        let agent_resume = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.resume_card",
                "args": {"workspace_id": "ops", "card_id": "T-1", "actor": "agent"}
            }),
        );
        assert_eq!(agent_resume["ok"], false);

        let resumed = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.resume_card",
                "args": {"workspace_id": "ops", "card_id": "T-1", "actor": "human"}
            }),
        );
        assert_eq!(resumed["ok"], true, "resume failed: {resumed}");
        assert!(resumed["card"]["hold_reason"].is_null());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_demo_init_and_clear() {
        if std::env::var_os("FLIGHTDECK_DEMO_SUBPROC").is_none() {
            let root = temp_dir("demo-subproc");
            let cache = root.join("cache");
            let cfg = root.join("config");
            std::fs::create_dir_all(&cache).unwrap();
            std::fs::create_dir_all(&cfg).unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "server::tests::dispatch_demo_init_and_clear"])
                .env("FLIGHTDECK_DEMO_SUBPROC", "1")
                .env("FLIGHTDECK_CACHE_DIR", &cache)
                .env("FLIGHTDECK_CONFIG_DIR", &cfg)
                .status()
                .unwrap();
            let _ = std::fs::remove_dir_all(&root);
            assert!(status.success(), "demo subprocess test failed");
            return;
        }

        let root = temp_dir("demo-run");
        let user_dir = root.join("user-proj");
        std::fs::create_dir_all(&user_dir).unwrap();
        let (runner, board, _notifier) = test_hub(&root);

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.init",
                    "args": {"dir": user_dir.to_string_lossy(), "preset": "simple"}
                }),
            )["ok"],
            true
        );

        let demo_init = dispatch(
            &runner,
            &board,
            &json!({"op": "act", "action": "board.init_demo", "args": {}}),
        );
        assert_eq!(demo_init["ok"], true, "init_demo failed: {demo_init}");
        assert_eq!(demo_init["workspaces"].as_array().unwrap().len(), 4);

        let state_with_demo = dispatch(&runner, &board, &json!({"op": "board_state"}));
        assert_eq!(
            state_with_demo["value"]["workspaces"]
                .as_array()
                .unwrap()
                .len(),
            5
        );

        let demo_clear = dispatch(
            &runner,
            &board,
            &json!({"op": "act", "action": "board.clear_demo", "args": {}}),
        );
        assert_eq!(demo_clear["ok"], true, "clear_demo failed: {demo_clear}");

        let state_after = dispatch(&runner, &board, &json!({"op": "board_state"}));
        let remaining = state_after["value"]["workspaces"].as_array().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["id"], "user-proj");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_v04_create_batch_and_report_result() {
        let root = temp_dir("v04-batch-report");
        let ws_dir = root.join("shop");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let (runner, board, _notifier) = test_hub(&root);

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.init",
                    "args": {"dir": ws_dir.to_string_lossy(), "preset": "multi-repo-pr", "name": "Shop"}
                }),
            )["ok"],
            true
        );
        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.patch_project",
                    "args": {"workspace_id": "shop", "patch": {"id_prefix": "BL", "max_attempts": 2}}
                }),
            )["ok"],
            true
        );

        let empty_batch = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.create_batch",
                "args": {"workspace_id": "shop", "items": []}
            }),
        );
        assert_eq!(empty_batch["ok"], false);

        let batch = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.create_batch",
                "args": {
                    "workspace_id": "shop",
                    "items": [
                        {"title": "Auth middleware", "scopes": ["api"], "priority": 1},
                        {"title": "Login form", "scopes": ["web"], "needs": ["BL-1"], "priority": 0}
                    ]
                }
            }),
        );
        assert_eq!(batch["ok"], true, "batch failed: {batch}");
        assert_eq!(batch["count"], 2);
        let cards = batch["cards"].as_array().unwrap();
        assert_eq!(cards[0]["id"], "BL-1");
        assert_eq!(cards[0]["scopes"], json!(["api"]));
        assert_eq!(cards[0]["priority"], 1);
        assert_eq!(cards[1]["id"], "BL-2");
        assert_eq!(cards[1]["needs"], json!(["BL-1"]));
        assert_eq!(cards[1]["priority"], 0);

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.move_card",
                    "args": {"workspace_id": "shop", "card_id": "BL-1", "to_col": "build"}
                }),
            )["ok"],
            true
        );

        let pass_build = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.report_result",
                "args": {
                    "workspace_id": "shop",
                    "card_id": "BL-1",
                    "verdict": "pass",
                    "sha": "abc1234",
                    "evidence": [{"text": "cargo test 50/50", "ok": true}],
                    "summary_changed": "Added JWT verification",
                    "summary_verified": "Unit and integration tests green",
                    "summary_risk": "Low — guarded behind feature flag"
                }
            }),
        );
        assert_eq!(pass_build["ok"], true, "report pass failed: {pass_build}");
        assert_eq!(pass_build["col"], "review");
        assert_eq!(
            pass_build["card"]["summary_changed"],
            "Added JWT verification"
        );
        assert_eq!(
            pass_build["card"]["summary_verified"],
            "Unit and integration tests green"
        );
        assert_eq!(
            pass_build["card"]["summary_risk"],
            "Low — guarded behind feature flag"
        );
        assert_eq!(pass_build["card"]["head_sha"], "abc1234");

        let pass_review = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.report_result",
                "args": {
                    "workspace_id": "shop",
                    "card_id": "BL-1",
                    "verdict": "pass",
                    "summary": "Cross-model review approved"
                }
            }),
        );
        assert_eq!(pass_review["ok"], true);
        assert_eq!(pass_review["col"], "lead_merge");

        let gate_report = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.report_result",
                "args": {
                    "workspace_id": "shop",
                    "card_id": "BL-1",
                    "verdict": "pass",
                    "summary": "Attempt to bypass gate"
                }
            }),
        );
        assert_eq!(gate_report["ok"], true);
        assert_eq!(gate_report["col"], "lead_merge");

        let fail_report = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.report_result",
                "args": {
                    "workspace_id": "shop",
                    "card_id": "BL-1",
                    "verdict": "fail",
                    "summary": "Missing token expiry test"
                }
            }),
        );
        assert_eq!(
            fail_report["ok"], true,
            "report fail errored: {fail_report}"
        );
        assert_eq!(fail_report["col"], "build");
        assert_eq!(fail_report["card"]["attempt_epoch"], 2);
        assert_eq!(fail_report["card"]["stale_evidence"], true);
        assert!(fail_report["card"]["hold_reason"].is_string());

        let held_report = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.report_result",
                "args": {
                    "workspace_id": "shop",
                    "card_id": "BL-1",
                    "verdict": "pass",
                    "summary": "Should be blocked while held"
                }
            }),
        );
        assert_eq!(held_report["ok"], false);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_v04_autopilot_guardrails_and_dry_run_tick() {
        let root = temp_dir("v04-autopilot");
        let ws_dir = root.join("pilot");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let (runner, board, _notifier) = test_hub(&root);

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.init",
                    "args": {"dir": ws_dir.to_string_lossy(), "preset": "simple", "name": "Pilot"}
                }),
            )["ok"],
            true
        );

        let agent_enable = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.autopilot_set",
                "args": {"workspace_id": "pilot", "enabled": true, "actor": "agent"}
            }),
        );
        assert_eq!(agent_enable["ok"], false);
        assert!(
            agent_enable["error"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains("human")
        );

        let human_enable = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.autopilot_set",
                "args": {"workspace_id": "pilot", "enabled": true, "actor": "human"}
            }),
        );
        assert_eq!(
            human_enable["ok"], true,
            "human autopilot_set failed: {human_enable}"
        );
        assert_eq!(human_enable["autopilot"], true);
        assert_eq!(human_enable["manifest"]["autopilot"], true);

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.create_batch",
                    "args": {
                        "workspace_id": "pilot",
                        "items": [
                            {"id": "P-1", "title": "Normal task", "priority": 0},
                            {"id": "P-2", "title": "Urgent task", "priority": 1},
                            {"id": "P-3", "title": "Blocked child", "needs": ["P-2"], "priority": 1}
                        ]
                    }
                }),
            )["ok"],
            true
        );

        let tick = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.autopilot_tick",
                "args": {"workspace_id": "pilot", "dry_run": true}
            }),
        );
        assert_eq!(tick["ok"], true, "autopilot_tick failed: {tick}");
        assert_eq!(tick["dry_run"], true);
        let plans = tick["plans"].as_array().unwrap();
        assert_eq!(plans.len(), 1);
        let dispatches = plans[0]["dispatches"].as_array().unwrap();
        assert_eq!(dispatches.len(), 2);
        assert_eq!(dispatches[0]["card_id"], "P-2");
        assert_eq!(dispatches[1]["card_id"], "P-1");
        assert!(
            plans[0]["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["card_id"] == "P-3")
        );

        let ctx = dispatch(
            &runner,
            &board,
            &json!({"op": "act", "action": "board.context", "args": {"workspace_id": "pilot"}}),
        );
        for card in ctx["context"]["cards"].as_array().unwrap() {
            assert_eq!(card["col"], "todo");
        }

        let sync_missing = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.sync_gh",
                "args": {"workspace_id": "pilot", "dry_run": true}
            }),
        );
        assert_eq!(sync_missing["ok"], false);
        assert!(
            sync_missing["error"]
                .as_str()
                .unwrap_or("")
                .contains("gh_repo")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_v04_register_remote_and_approve_run_hook() {
        let root = temp_dir("v04-remote-hook");
        let ws_dir = root.join("localproj");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let (runner, board, _notifier) = test_hub(&root);

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.init",
                    "args": {"dir": ws_dir.to_string_lossy(), "preset": "simple", "name": "Local"}
                }),
            )["ok"],
            true
        );

        let started = Instant::now();
        let reg_remote = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.register_remote",
                "args": {
                    "machine": "nonexistent-remote-test",
                    "remote_ws_id": "shopms",
                    "remote_root": "/Users/dev/shopms",
                    "local_id": "shopms-remote"
                }
            }),
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "register_remote should not block"
        );
        assert_eq!(
            reg_remote["ok"], true,
            "register_remote failed: {reg_remote}"
        );
        assert_eq!(reg_remote["workspace_id"], "shopms-remote");
        assert_eq!(
            reg_remote["workspace"]["machine"],
            "nonexistent-remote-test"
        );

        let state = dispatch(&runner, &board, &json!({"op": "board_state"}));
        assert_eq!(state["ok"], true);
        let remote_ws = state["value"]["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["id"] == "shopms-remote")
            .expect("registered remote workspace should appear in board_state");
        assert_eq!(remote_ws["remote_machine"], "nonexistent-remote-test");
        assert_eq!(remote_ws["remote_offline"], true);

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.create_batch",
                    "args": {
                        "workspace_id": "local",
                        "items": [
                            {"id": "G-1", "title": "Approve no hook", "col": "gate"},
                            {"id": "G-2", "title": "Approve with none hook", "col": "gate"}
                        ]
                    }
                }),
            )["ok"],
            true
        );

        let agent_blocked = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.approve_card",
                "args": {
                    "workspace_id": "local",
                    "card_id": "G-1",
                    "actor": "agent",
                    "run_hook": true
                }
            }),
        );
        assert_eq!(agent_blocked["ok"], false);

        let approve_no_hook = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.approve_card",
                "args": {
                    "workspace_id": "local",
                    "card_id": "G-1",
                    "actor": "human",
                    "run_hook": false
                }
            }),
        );
        assert_eq!(
            approve_no_hook["ok"], true,
            "approve no hook failed: {approve_no_hook}"
        );
        assert_eq!(approve_no_hook["col"], "done");
        assert!(approve_no_hook.get("hook_result").is_none());

        let approve_none_hook = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.approve_card",
                "args": {
                    "workspace_id": "local",
                    "card_id": "G-2",
                    "actor": "human",
                    "run_hook": true
                }
            }),
        );
        assert_eq!(
            approve_none_hook["ok"], true,
            "approve with GateHook::None failed: {approve_none_hook}"
        );
        assert_eq!(approve_none_hook["col"], "done");
        assert!(approve_none_hook.get("hook_result").is_none());

        assert!(
            build_remote_approve_args("sbx", "--run-hook", &HashMap::new(), Actor::Agent, false)
                .is_err()
        );
        assert!(
            build_remote_approve_args(
                "sbx",
                "SBX-1",
                &HashMap::from([("--actor".to_string(), 0)]),
                Actor::Agent,
                false
            )
            .is_err()
        );
        assert!(build_remote_bounce_args("sbx", "SBX-1", Some("--help")).is_err());
        assert!(build_remote_bounce_args("sbx", "--help", None).is_err());
        assert!(build_remote_resume_args("sbx", "--actor=human", Actor::Agent).is_err());
        assert!(build_remote_create_args("sbx", "--col", None, None, &[], None).is_err());
        assert!(
            build_remote_create_args("sbx", "Valid title", Some("--id"), None, &[], None).is_err()
        );
        assert!(
            build_remote_create_args("sbx", "Valid title", None, None, &[], Some("--id")).is_err()
        );
        let safe_create = build_remote_create_args(
            "sbx",
            "Ship checkout",
            Some("todo"),
            Some("SBX-9"),
            &["api".into(), "web".into()],
            Some("Handle retries"),
        )
        .unwrap();
        assert_eq!(
            safe_create,
            vec![
                "create",
                "sbx",
                "Ship checkout",
                "--col=todo",
                "--id=SBX-9",
                "--scope=api,web",
                "--body=Handle retries",
            ]
        );
        let safe_approve = build_remote_approve_args(
            "sbx",
            "SBX-9",
            &HashMap::from([("OD-1".to_string(), 1)]),
            Actor::Human,
            true,
        )
        .unwrap();
        assert_eq!(
            safe_approve,
            vec![
                "approve",
                "sbx",
                "SBX-9",
                "OD-1=1",
                "--actor=human",
                "--run-hook"
            ]
        );

        let remote_bad_approve = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.approve_card",
                "args": {
                    "workspace_id": "shopms-remote",
                    "card_id": "--run-hook",
                    "actor": "agent"
                }
            }),
        );
        assert_eq!(remote_bad_approve["ok"], false);
        assert!(
            remote_bad_approve["error"]
                .as_str()
                .unwrap_or("")
                .contains("invalid card_id")
        );
        let remote_bad_bounce = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.bounce_card",
                "args": {
                    "workspace_id": "shopms-remote",
                    "card_id": "SBX-1",
                    "note": "--help"
                }
            }),
        );
        assert_eq!(remote_bad_bounce["ok"], false);
        assert!(
            remote_bad_bounce["error"]
                .as_str()
                .unwrap_or("")
                .contains("cannot start with '-'")
        );
        let remote_bad_create = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.create_card",
                "args": {
                    "workspace_id": "shopms-remote",
                    "title": "--col",
                    "col": "todo"
                }
            }),
        );
        assert_eq!(remote_bad_create["ok"], false);
        assert!(
            remote_bad_create["error"]
                .as_str()
                .unwrap_or("")
                .contains("cannot start with '-'")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_v05_sync_state_and_export() {
        if std::env::var_os("FLIGHTDECK_SYNC_SUBPROC").is_none() {
            let root = temp_dir("sync-subproc");
            let cache = root.join("cache");
            let cfg = root.join("config");
            std::fs::create_dir_all(&cache).unwrap();
            std::fs::create_dir_all(&cfg).unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "server::tests::dispatch_v05_sync_state_and_export",
                ])
                .env("FLIGHTDECK_SYNC_SUBPROC", "1")
                .env("FLIGHTDECK_CACHE_DIR", &cache)
                .env("FLIGHTDECK_CONFIG_DIR", &cfg)
                .status()
                .unwrap();
            let _ = std::fs::remove_dir_all(&root);
            assert!(status.success(), "sync_state subprocess test failed");
            return;
        }

        let root = temp_dir("v05-sync-run");
        let bare_repo = root.join("state.git");
        let bare_init = Command::new("git")
            .args(["init", "--bare"])
            .arg(&bare_repo)
            .output()
            .unwrap();
        assert!(bare_init.status.success(), "git init --bare failed");
        let state_repo_url = bare_repo.to_string_lossy().into_owned();

        let hub_a_root = root.join("hub-a");
        let hub_b_root = root.join("hub-b");
        let ws_a = root.join("checkout-a");
        let ws_b = root.join("checkout-b");
        for d in [&hub_a_root, &hub_b_root, &ws_a, &ws_b] {
            std::fs::create_dir_all(d).unwrap();
        }
        for repo in [&ws_a, &ws_b] {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(repo)
                    .args(["init", "-q"])
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(repo)
                    .args(["remote", "add", "origin", "git@github.com:acme/shopms.git"])
                    .status()
                    .unwrap()
                    .success()
            );
        }

        let (runner_a, board_a, _) = test_hub(&hub_a_root);
        let (runner_b, board_b, _) = test_hub(&hub_b_root);
        machine::set_state_repo(
            &hub_a_root.join("machine.json"),
            Some(state_repo_url.clone()),
        )
        .unwrap();
        machine::set_state_repo(&hub_b_root.join("machine.json"), Some(state_repo_url)).unwrap();

        assert_eq!(
            dispatch(
                &runner_a,
                &board_a,
                &json!({
                    "op": "act",
                    "action": "board.init",
                    "args": {"dir": ws_a.to_string_lossy(), "preset": "simple", "name": "ShopMS"}
                }),
            )["ok"],
            true
        );
        assert_eq!(
            dispatch(
                &runner_b,
                &board_b,
                &json!({
                    "op": "act",
                    "action": "board.init",
                    "args": {"dir": ws_b.to_string_lossy(), "preset": "simple", "name": "ShopMS"}
                }),
            )["ok"],
            true
        );

        for b in [&board_a, &board_b] {
            b.patch_project(
                "shopms",
                ProjectPatch {
                    sync_enabled: Some(true),
                    ..Default::default()
                },
                false,
                Actor::Human,
            )
            .unwrap();
        }

        let created = dispatch(
            &runner_a,
            &board_a,
            &json!({
                "op": "act",
                "action": "board.create_card",
                "args": {
                    "workspace_id": "shopms",
                    "id": "SM-1",
                    "title": "Sync checkout card",
                    "body": "Line one\nLine two"
                }
            }),
        );
        assert_eq!(created["ok"], true);

        let exp = dispatch(
            &runner_a,
            &board_a,
            &json!({
                "op": "act",
                "action": "board.export",
                "args": {"workspace_id": "shopms"}
            }),
        );
        assert_eq!(exp["ok"], true, "export failed: {exp}");
        assert_eq!(exp["export"]["project_key"], "github.com/acme/shopms");
        assert_eq!(exp["export"]["cards"][0]["id"], "SM-1");
        assert_eq!(
            exp["export"]["cards"][0]["brief"].as_array().unwrap().len(),
            2
        );

        let sync_a = dispatch(
            &runner_a,
            &board_a,
            &json!({
                "op": "act",
                "action": "board.sync_state",
                "args": {"workspace_id": "shopms"}
            }),
        );
        assert_eq!(sync_a["ok"], true, "sync_a failed: {sync_a}");
        assert_eq!(sync_a["report"]["status"], "synced");

        let sync_b_all = dispatch(
            &runner_b,
            &board_b,
            &json!({
                "op": "act",
                "action": "board.sync_state",
                "args": {}
            }),
        );
        assert_eq!(sync_b_all["ok"], true, "sync_b_all failed: {sync_b_all}");
        assert_eq!(sync_b_all["pulled"], 1);
        assert_eq!(sync_b_all["reports"].as_array().unwrap().len(), 1);

        let exp_b = dispatch(
            &runner_b,
            &board_b,
            &json!({
                "op": "act",
                "action": "board.export",
                "args": {"workspace_id": "shopms"}
            }),
        );
        assert_eq!(exp_b["ok"], true);
        assert_eq!(exp_b["export"]["cards"].as_array().unwrap().len(), 1);
        assert_eq!(exp_b["export"]["cards"][0]["id"], "SM-1");

        let reg_peer = dispatch(
            &runner_a,
            &board_a,
            &json!({
                "op": "act",
                "action": "board.register_remote",
                "args": {
                    "machine": "unreachable-peer-test",
                    "remote_ws_id": "shopms-peer",
                    "remote_root": "/Users/peer/shopms",
                    "local_id": "shopms-peer"
                }
            }),
        );
        assert_eq!(reg_peer["ok"], true);
        let mut reg = machine::load_registry_from(board_a.registry_path());
        for w in &mut reg.workspaces {
            if w.id == "shopms-peer" {
                w.project_key = Some("github.com/acme/shopms".into());
            }
        }
        machine::save_registry_to(board_a.registry_path(), &reg).unwrap();

        let hybrid_move = dispatch(
            &runner_a,
            &board_a,
            &json!({
                "op": "act",
                "action": "board.move_card",
                "args": {
                    "workspace_id": "shopms-peer",
                    "card_id": "SM-1",
                    "to_col": "gate"
                }
            }),
        );
        assert_eq!(
            hybrid_move["ok"], true,
            "hybrid move should run locally: {hybrid_move}"
        );
        assert_eq!(hybrid_move["col"], "gate");

        assert_eq!(
            dispatch(
                &runner_a,
                &board_a,
                &json!({
                    "op": "act",
                    "action": "board.patch_project",
                    "args": {
                        "workspace_id": "shopms",
                        "patch": {"autopilot_machine": "unreachable-peer-test"}
                    }
                }),
            )["ok"],
            true
        );
        assert_eq!(
            remote_autopilot_peer(&board_a, "shopms"),
            Some(("unreachable-peer-test".into(), "shopms-peer".into()))
        );

        let agent_delete = dispatch(
            &runner_a,
            &board_a,
            &json!({
                "op": "act",
                "action": "board.delete_card",
                "args": {"workspace_id": "shopms", "card_id": "SM-1", "actor": "agent"}
            }),
        );
        assert_eq!(agent_delete["ok"], false);

        let human_delete = dispatch(
            &runner_a,
            &board_a,
            &json!({
                "op": "act",
                "action": "board.delete_card",
                "args": {"workspace_id": "shopms", "card_id": "SM-1", "actor": "human"}
            }),
        );
        assert_eq!(
            human_delete["ok"], true,
            "human delete failed: {human_delete}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_v05_remote_proxy_builders_and_injection_rejection() {
        let root = temp_dir("v05-remote-proxy");
        let (runner, board, _notifier) = test_hub(&root);

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.register_remote",
                    "args": {
                        "machine": "nonexistent-peer-v05",
                        "remote_ws_id": "shopms",
                        "remote_root": "/Users/dev/shopms",
                        "local_id": "shopms-remote"
                    }
                }),
            )["ok"],
            true
        );

        let ok_move = build_remote_move_args("shopms", "BL-1", "review", Actor::Agent).unwrap();
        assert_eq!(
            ok_move,
            vec!["move", "shopms", "BL-1", "review", "--actor=agent"]
        );
        assert!(build_remote_move_args("shopms", "--actor=human", "review", Actor::Agent).is_err());
        assert!(build_remote_move_args("shopms", "BL-1", "--human", Actor::Agent).is_err());

        let ok_reval = build_remote_revalidate_args(
            "shopms",
            "BL-1",
            Some("deadbeef"),
            Some(&[EvidenceBadge {
                text: "tests ok".into(),
                ok: true,
            }]),
            Some("All green"),
        )
        .unwrap();
        assert_eq!(ok_reval[0], "revalidate");
        assert_eq!(ok_reval[3], "--sha=deadbeef");
        assert_eq!(ok_reval[4], "--summary=All green");
        assert!(ok_reval[5].starts_with("--evidence=["));
        assert!(build_remote_revalidate_args("shopms", "-x", None, None, None).is_err());
        assert!(
            build_remote_revalidate_args("shopms", "BL-1", Some("--help"), None, None).is_err()
        );
        assert!(
            build_remote_revalidate_args("shopms", "BL-1", None, None, Some("--help")).is_err()
        );

        let ok_link =
            build_remote_link_terminal_args("shopms", "BL-1", "local:t77", Some("api")).unwrap();
        assert_eq!(
            ok_link,
            vec![
                "link-terminal",
                "shopms",
                "BL-1",
                "local:t77",
                "--track=api"
            ]
        );
        assert!(build_remote_link_terminal_args("shopms", "--help", "local:t77", None).is_err());
        assert!(build_remote_link_terminal_args("shopms", "BL-1", "--track=x", None).is_err());
        assert!(
            build_remote_link_terminal_args("shopms", "BL-1", "local:t77", Some("--help")).is_err()
        );

        let ok_run = build_remote_run_args("shopms", "BL-1", "codex", Some("mbp-2")).unwrap();
        assert_eq!(
            ok_run,
            vec!["run", "shopms", "BL-1", "--tool=codex", "--machine=mbp-2"]
        );
        assert!(build_remote_run_args("shopms", "--tool=x", "claude", None).is_err());
        assert!(build_remote_run_args("shopms", "BL-1", "--machine=x", None).is_err());
        assert!(build_remote_run_args("shopms", "BL-1", "claude", Some("--help")).is_err());

        let ok_report = build_remote_report_args(
            "shopms",
            "BL-1",
            &WorkerReport {
                verdict: "pass".into(),
                summary: Some("Done".into()),
                head_sha: Some("abc1234".into()),
                evidence: None,
                summary_changed: Some("Fixed auth".into()),
                summary_verified: Some("cargo test".into()),
                summary_risk: Some("Low".into()),
            },
        )
        .unwrap();
        assert_eq!(
            ok_report,
            vec![
                "report",
                "shopms",
                "BL-1",
                "--verdict=pass",
                "--summary=Done",
                "--sha=abc1234",
                "--changed=Fixed auth",
                "--verified=cargo test",
                "--risk=Low",
            ]
        );
        assert!(
            build_remote_report_args(
                "shopms",
                "BL-1",
                &WorkerReport {
                    verdict: "pass".into(),
                    summary: Some("--verdict=fail".into()),
                    head_sha: None,
                    evidence: None,
                    summary_changed: None,
                    summary_verified: None,
                    summary_risk: None,
                }
            )
            .is_err()
        );

        let ok_patch =
            build_remote_patch_args("shopms", &json!({"name": "Shop"}), true, Actor::Human)
                .unwrap();
        assert_eq!(
            ok_patch,
            vec![
                "patch",
                "shopms",
                r#"{"name":"Shop"}"#,
                "--actor=human",
                "--dry-run"
            ]
        );

        let cols: Vec<ColumnDef> = serde_json::from_value(json!([
            {"id": "todo", "name": "Todo", "kind": "queue"},
            {"id": "done", "name": "Done", "kind": "done"}
        ]))
        .unwrap();
        let ok_cols = build_remote_columns_set_args("shopms", &cols, false, Actor::Human).unwrap();
        assert_eq!(ok_cols[0], "columns-set");
        assert_eq!(ok_cols[1], "shopms");
        assert!(ok_cols[2].starts_with('['));
        assert_eq!(ok_cols[3], "--actor=human");

        let ok_delete = build_remote_delete_args("shopms", "BL-1", Actor::Human).unwrap();
        assert_eq!(ok_delete, vec!["delete", "shopms", "BL-1", "--actor=human"]);
        assert!(build_remote_delete_args("shopms", "--actor=human", Actor::Agent).is_err());

        for (action, args) in [
            (
                "board.move_card",
                json!({"workspace_id": "shopms-remote", "card_id": "--actor=human", "to_col": "done"}),
            ),
            (
                "board.delete_card",
                json!({"workspace_id": "shopms-remote", "card_id": "--actor=human", "actor": "agent"}),
            ),
            (
                "board.revalidate_card",
                json!({"workspace_id": "shopms-remote", "card_id": "BL-1", "sha": "--help"}),
            ),
            (
                "board.link_terminal",
                json!({"workspace_id": "shopms-remote", "card_id": "BL-1", "terminal": "--track=x"}),
            ),
            (
                "board.prepare_run",
                json!({"workspace_id": "shopms-remote", "card_id": "BL-1", "tool": "--help"}),
            ),
            (
                "board.report_result",
                json!({"workspace_id": "shopms-remote", "card_id": "BL-1", "verdict": "pass", "summary": "--help"}),
            ),
        ] {
            let resp = dispatch(
                &runner,
                &board,
                &json!({"op": "act", "action": action, "args": args}),
            );
            assert_eq!(
                resp["ok"], false,
                "expected injection rejection for {action}: {resp}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_v06_modes_ask_reply_followup_spawn_and_remote_injection() {
        let root = temp_dir("v06-coord");
        let ws_dir = root.join("shopms");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let (runner, board, _notifier) = test_hub(&root);

        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.init",
                    "args": {
                        "dir": ws_dir.to_string_lossy(),
                        "preset": "shared-trunk",
                        "name": "ShopMS"
                    }
                }),
            )["ok"],
            true
        );

        // Agent cannot change orchestration mode (human-only).
        let agent_mode = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.set_mode",
                "args": {
                    "workspace_id": "shopms",
                    "mode": "coordinator",
                    "coordinator_terminal": "nhons-macbook-pro/t112",
                    "actor": "agent"
                }
            }),
        );
        assert_eq!(agent_mode["ok"], false);

        // Human switches to Coordinator + attaches terminal.
        let coord_mode = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.set_mode",
                "args": {
                    "workspace_id": "shopms",
                    "mode": "coordinator",
                    "coordinator_terminal": "nhons-macbook-pro/t112"
                }
            }),
        );
        assert_eq!(coord_mode["ok"], true, "set_mode failed: {coord_mode}");
        assert_eq!(coord_mode["mode"], "coordinator");
        assert_eq!(coord_mode["autopilot"], true);
        assert_eq!(coord_mode["coordinator_terminal"], "nhons-macbook-pro/t112");

        // Switching to autopilot preserves coordinator_terminal unless cleared.
        let ap_mode = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.set_mode",
                "args": {
                    "workspace_id": "shopms",
                    "mode": "autopilot"
                }
            }),
        );
        assert_eq!(ap_mode["ok"], true);
        assert_eq!(ap_mode["mode"], "autopilot");
        assert_eq!(ap_mode["coordinator_terminal"], "nhons-macbook-pro/t112");

        // Clear coordinator terminal and switch back to Coordinator without terminal.
        let cleared_mode = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.set_mode",
                "args": {
                    "workspace_id": "shopms",
                    "mode": "coordinator",
                    "clear_coordinator": true
                }
            }),
        );
        assert_eq!(cleared_mode["ok"], true);
        assert!(cleared_mode["coordinator_terminal"].is_null());

        // Set autopilot_machine and verify spawn_coordinator defaults machine to it.
        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.patch_project",
                    "args": {
                        "workspace_id": "shopms",
                        "patch": {"autopilot_machine": "nhons-macbook-pro", "max_attempts": 2}
                    }
                }),
            )["ok"],
            true
        );
        let spawn_default = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.spawn_coordinator",
                "args": {"workspace_id": "shopms"}
            }),
        );
        assert_eq!(
            spawn_default["ok"], true,
            "spawn_coordinator failed: {spawn_default}"
        );
        assert_eq!(spawn_default["plan"]["machine"], "nhons-macbook-pro");
        assert_eq!(spawn_default["plan"]["argv"][0], "claude");

        let spawn_override = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.spawn_coordinator",
                "args": {"workspace_id": "shopms", "tool": "codex", "machine": "mbp-local"}
            }),
        );
        assert_eq!(spawn_override["ok"], true);
        assert_eq!(spawn_override["plan"]["machine"], "mbp-local");
        assert_eq!(spawn_override["plan"]["argv"][0], "codex");

        // Create card, link worker terminal, ask -> inbox -> direct reply -> escalate blank reply -> followup.
        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.create_card",
                    "args": {"workspace_id": "shopms", "id": "S-1", "title": "Check null payload", "col": "swarm"}
                }),
            )["ok"],
            true
        );
        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.link_terminal",
                    "args": {"workspace_id": "shopms", "card_id": "S-1", "terminal": "__nonexistent_worker_t99"}
                }),
            )["ok"],
            true
        );

        let ask1 = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.ask",
                "args": {
                    "workspace_id": "shopms",
                    "card_id": "S-1",
                    "question": "Use strict null check?",
                    "from_terminal": "__nonexistent_worker_t99"
                }
            }),
        );
        assert_eq!(ask1["ok"], true, "ask1 failed: {ask1}");
        assert_eq!(ask1["ask_id"], "ask-1");

        let inbox = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.inbox",
                "args": {"workspace_id": "shopms"}
            }),
        );
        assert_eq!(inbox["ok"], true);
        assert_eq!(inbox["events"].as_array().unwrap().len(), 1);
        assert_eq!(inbox["events"][0]["kind"], "worker_ask");

        // Direct reply returns worker terminal and marks ask-1 answered.
        let reply1 = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.reply",
                "args": {
                    "workspace_id": "shopms",
                    "card_id": "S-1",
                    "ask_id": "ask-1",
                    "answer": "Yes, enforce strict null check"
                }
            }),
        );
        assert_eq!(reply1["ok"], true, "reply1 failed: {reply1}");
        assert_eq!(reply1["terminal"], "__nonexistent_worker_t99");
        assert_eq!(
            reply1["card"]["asks"][0]["answer"],
            "Yes, enforce strict null check"
        );

        // Blank answer without escalate_po fails; with escalate_po: true succeeds & adds dec-ask-2.
        let ask2 = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.ask",
                "args": {
                    "workspace_id": "shopms",
                    "card_id": "S-1",
                    "question": "Allow admin password reset?"
                }
            }),
        );
        assert_eq!(ask2["ok"], true);
        assert_eq!(ask2["ask_id"], "ask-2");

        let bad_blank = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.reply",
                "args": {
                    "workspace_id": "shopms",
                    "card_id": "S-1",
                    "ask_id": "ask-2",
                    "answer": ""
                }
            }),
        );
        assert_eq!(bad_blank["ok"], false);

        let esc_reply = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.reply",
                "args": {
                    "workspace_id": "shopms",
                    "card_id": "S-1",
                    "ask_id": "ask-2",
                    "answer": "",
                    "escalate_po": true
                }
            }),
        );
        assert_eq!(esc_reply["ok"], true, "escalate reply failed: {esc_reply}");
        assert_eq!(esc_reply["card"]["asks"][1]["escalated_to_po"], true);
        assert_eq!(
            esc_reply["card"]["asks"][1]["answer"],
            "Escalated to PO for decision"
        );
        assert!(
            esc_reply["card"]["decisions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["id"] == "dec-ask-2")
        );

        // Follow-up returns existing worker terminal; exceeding max_attempts as agent trips circuit breaker.
        let fu1 = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.followup",
                "args": {
                    "workspace_id": "shopms",
                    "card_id": "S-1",
                    "feedback": "Add edge case test for empty payload",
                    "actor": "agent"
                }
            }),
        );
        assert_eq!(fu1["ok"], true, "followup1 failed: {fu1}");
        assert_eq!(fu1["terminal"], "__nonexistent_worker_t99");
        assert_eq!(fu1["card"]["attempt_epoch"], 2);

        let fu2 = dispatch(
            &runner,
            &board,
            &json!({
                "op": "act",
                "action": "board.followup",
                "args": {
                    "workspace_id": "shopms",
                    "card_id": "S-1",
                    "feedback": "Retry again",
                    "actor": "agent"
                }
            }),
        );
        assert_eq!(fu2["ok"], true);
        assert!(fu2["terminal"].is_null());
        assert!(fu2["card"]["hold_reason"].as_str().is_some());

        // Remote flag-injection validation for all new v0.6 remote builders and dispatch.
        assert_eq!(
            dispatch(
                &runner,
                &board,
                &json!({
                    "op": "act",
                    "action": "board.register_remote",
                    "args": {
                        "machine": "nonexistent-peer-v06",
                        "remote_ws_id": "shopms",
                        "remote_root": "/Users/dev/shopms",
                        "local_id": "shopms-remote-v06"
                    }
                }),
            )["ok"],
            true
        );

        assert_eq!(
            build_remote_mode_args(
                "shopms",
                OrchestrationMode::Coordinator,
                Some(Some("nhons-macbook-pro/t112")),
                Actor::Human,
            )
            .unwrap(),
            vec![
                "mode",
                "shopms",
                "coordinator",
                "--coordinator=nhons-macbook-pro/t112",
                "--actor=human"
            ]
        );
        assert!(
            build_remote_mode_args(
                "shopms",
                OrchestrationMode::Coordinator,
                Some(Some("--clear-coordinator")),
                Actor::Human,
            )
            .is_err()
        );
        assert_eq!(
            build_remote_reply_args("shopms", "S-1", "ask-2", "", true).unwrap(),
            vec!["reply", "shopms", "S-1", "ask-2", "--escalate"]
        );
        assert!(build_remote_reply_args("shopms", "S-1", "ask-2", "", false).is_err());
        assert!(build_remote_reply_args("shopms", "S-1", "ask-2", "--escalate", false).is_err());
        assert!(build_remote_ask_args("shopms", "--help", "q", None).is_err());
        assert!(build_remote_ask_args("shopms", "S-1", "--from=x", None).is_err());
        assert!(build_remote_ask_args("shopms", "S-1", "q", Some("--help")).is_err());
        assert!(
            build_remote_followup_args("shopms", "S-1", "--actor=human", Actor::Agent).is_err()
        );
        assert!(build_remote_spawn_coordinator_args("shopms", Some("--help"), None).is_err());
        assert!(build_remote_spawn_coordinator_args("shopms", None, Some("--help")).is_err());

        for (action, args) in [
            (
                "board.set_mode",
                json!({"workspace_id": "shopms-remote-v06", "mode": "coordinator", "coordinator_terminal": "--help"}),
            ),
            (
                "board.spawn_coordinator",
                json!({"workspace_id": "shopms-remote-v06", "tool": "--help"}),
            ),
            (
                "board.ask",
                json!({"workspace_id": "shopms-remote-v06", "card_id": "S-1", "question": "--from=x"}),
            ),
            (
                "board.reply",
                json!({"workspace_id": "shopms-remote-v06", "card_id": "S-1", "ask_id": "ask-1", "answer": "--escalate"}),
            ),
            (
                "board.followup",
                json!({"workspace_id": "shopms-remote-v06", "card_id": "S-1", "feedback": "--actor=human"}),
            ),
        ] {
            let resp = dispatch(
                &runner,
                &board,
                &json!({"op": "act", "action": action, "args": args}),
            );
            assert_eq!(
                resp["ok"], false,
                "expected injection rejection for {action}: {resp}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
