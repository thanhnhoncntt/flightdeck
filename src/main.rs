//! Flightdeck CLI: lightweight routines & board hub daemon, T3-style durable routines controls,
//! multi-project board & multi-PC Git ops, macOS/Linux system notifications, and Herdr App installer.

mod app;
mod board;
mod board_ops;
mod machine;
mod notify;
mod paths;
mod routine;
mod runner;
mod schedule;
mod server;
mod skill;

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

const USAGE: &str = "flightdeck: lightweight Herdr App companion (Multi-Project Board, Swarm Graph, Orca Bell, Durable Routines).

    flightdeck --version
    flightdeck --skill | skill                      print the agent skill guide
    flightdeck hub                                  run the routines & board hub in the foreground
    flightdeck hub start|stop|status|ping           manage the background hub
    flightdeck app install [--from <dir>] [--watch] [--switch]
                                                    install flightdeck layout + mod into Herdr app
    flightdeck app uninstall                        remove flightdeck layout + mod and switch to main
    flightdeck board detect [dir]                   inspect a local project directory read-only
    flightdeck board schema                         print v0.5 board schema, bounds, and actor policy
    flightdeck board context <ws-id>                print compact single-workspace snapshot (no secrets)
    flightdeck board export <ws-id>                 print full single-workspace snapshot for remote peers (no secrets)
    flightdeck board sync-state [ws-id]             sync workspace(s) with configured private git state_repo
    flightdeck board demo [--clear]                 load or clear the isolated 4-workspace demo board
    flightdeck board init [preset] [dir] [name]     initialize & register a workspace board
    flightdeck board register <dir>                 register an existing .flightdeck workspace
    flightdeck board register-remote <machine> <remote-ws-id> <remote-root> [local-id]
                                                    bridge a remote machine workspace over hc exec
    flightdeck board list                           show board state across all registered workspaces
    flightdeck board patch <ws-id> <json|@file> [--dry-run] [--actor human|agent]
                                                    apply a bounded patch to project.json
    flightdeck board columns-set <ws-id> <json|@file> [--dry-run] [--actor human|agent]
                                                    validate and replace workspace columns
    flightdeck board create <ws-id> <title> [--col <col>] [--id <id>] [--scope <a,b>] [--body <text>]
                                                    create a new task card
    flightdeck board batch <ws-id> <json|@file>     validate and create up to 25 task cards (rolls back on write error)
    flightdeck board move <ws-id> <card-id> <col> [--actor human|agent]
                                                    move a card to another column (enforces agent under HC_TERMINAL_ID)
    flightdeck board report <ws-id> <card-id> --verdict pass|fail [--summary <text>] [--sha <hex>] [--evidence <json|@file>] [--changed <text>] [--verified <text>] [--risk <text>]
                                                    report worker pass/fail verdict and optional 3-line PO summary
    flightdeck board approve <ws-id> <card-id> [decision=idx...] [--run-hook] [--actor human|agent]
                                                    approve a card at its gate (enforces agent under HC_TERMINAL_ID)
    flightdeck board bounce <ws-id> <card-id> [note]
                                                    bounce a card back with an optional note
    flightdeck board revalidate <ws-id> <card-id> [--sha <sha>] [--summary <text>] [--evidence <json|@file>]
                                                    clear stale evidence with a commit SHA and/or passing checks
    flightdeck board resume <ws-id> <card-id> [--actor human|agent]
                                                    clear hold_reason on a card (human-only)
    flightdeck board delete <ws-id> <card-id> [--actor human|agent]
                                                    delete a card and record a sync tombstone (human-only)
    flightdeck board autopilot <ws-id> on|off|tick [--dry-run] [--actor human|agent]
                                                    enable/pause autopilot (human-only to enable) or run one tick
    flightdeck board mode <ws-id> observer|coordinator|autopilot [--coordinator <term>|--clear-coordinator] [--actor human|agent]
                                                    set orchestration mode and optional Coordinator terminal (human-only)
    flightdeck board ask <ws-id> <card-id> <question> [--from <term>]
                                                    record a worker question and wake the Coordinator
    flightdeck board reply <ws-id> <card-id> <ask-id> [answer] [--escalate]
                                                    reply to a worker question (or escalate to PO) and deliver via hc send
    flightdeck board followup <ws-id> <card-id> <feedback> [--actor human|agent]
                                                    send round-2 feedback directly into the existing worker terminal
    flightdeck board inbox <ws-id>                  print host-local Coordinator events from .flightdeck/coord-inbox.json
    flightdeck board spawn-coordinator <ws-id> [--tool claude|codex|agy] [--machine <m>]
                                                    prepare a RunPlan to spawn a Wake-on-Event Coordinator session
    flightdeck board sync-gh <ws-id> [--dry-run]    sync open GitHub issues into the workspace board
    flightdeck board run <ws-id> <card-id> [--tool claude|codex|agy] [--machine <name>]
                                                    prepare a worktree and execution plan for an agent
    flightdeck board link-terminal <ws-id> <card-id> <terminal> [--track <label>]
                                                    link a Herdr terminal address to a card track
    flightdeck board overlaps <ws-id>               scan active branches for overlapping modified files
    flightdeck board claim <state-repo> <claim-key> [ttl-secs] [--profile <name>]
                                                    atomically claim refs/claims/<key> in state repo
    flightdeck board release <state-repo> <claim-key> [--profile <name>]
                                                    release refs/claims/<key> held by this machine
    flightdeck board commit-trunk <repo-dir> <message> <path1> [path2...]
                                                    commit only leased paths via a temporary git index
    flightdeck machine show                         print host-local machine.json configuration
    flightdeck machine init                         initialize ~/.config/flightdeck/machine.json
    flightdeck machine set-state-repo <url|--clear> configure or clear the default private git state_repo
    flightdeck machine set-max-swarms <1..=12>      set machine-wide concurrent autopilot worker limit
    flightdeck routines list                        list configured routines and recent runs
    flightdeck routines run <slug>                  trigger a routine immediately
    flightdeck routines stop <slug> <run-id>        stop a running or waiting routine
    flightdeck routines answer <slug> <run-id> <choice> [note]
                                                    answer a pending approval gate
    flightdeck routines init [t3-approval|daily|shell] [slug] [cwd]
                                                    create a starter routine file in ~/.config/flightdeck/routines
    flightdeck notify --title <t> --body <b> [--subtitle <s>]
                                                    post a desktop system notification";

fn fail(msg: &str) -> ! {
    eprintln!("flightdeck: {msg}");
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V" | "version") => {
            println!("flightdeck {}", env!("CARGO_PKG_VERSION"));
        }
        Some("--skill" | "skill") => {
            print!("{}", skill::SKILL_MD);
        }
        Some("hub") => cmd_hub(&args[1..]),
        Some("app") => cmd_app(&args[1..]),
        Some("board") => cmd_board(&args[1..]),
        Some("machine") => cmd_machine(&args[1..]),
        Some("routines") => cmd_routines(&args[1..]),
        Some("notify") => cmd_notify(&args[1..]),
        _ => {
            println!("{USAGE}");
        }
    }
}

fn cmd_hub(args: &[String]) {
    match args.first().map(String::as_str) {
        None => {
            if let Err(e) = server::run_hub() {
                fail(&e);
            }
        }
        Some("start") => match server::hub_start() {
            Ok(info) => println!("{info}"),
            Err(e) => fail(&e),
        },
        Some("stop") => {
            server::hub_stop();
            println!("flightdeck hub stopped");
        }
        Some("ping") => match server::request_unix(&json!({"op": "ping"})) {
            Ok(v) if v["ok"] == true => println!("{v}"),
            Ok(v) => fail(&format!("hub error: {v}")),
            Err(e) => fail(&e),
        },
        Some("status") => match server::request_unix(&json!({"op": "state"})) {
            Ok(v) => println!(
                "{}",
                serde_json::to_string_pretty(&v["value"]["tiles"]).unwrap_or_default()
            ),
            Err(e) => fail(&e),
        },
        _ => fail(USAGE),
    }
}

fn cmd_app(args: &[String]) {
    match args.first().map(String::as_str) {
        Some("install") => {
            let from = args
                .iter()
                .position(|a| a == "--from")
                .and_then(|i| args.get(i + 1))
                .map(PathBuf::from)
                .unwrap_or_else(app::default_app_source);
            let switch = args.iter().any(|a| a == "--switch");
            let watch = args.iter().any(|a| a == "--watch");
            let home = paths::herdr_app_home();
            match app::install(&from, &home, switch) {
                Ok(lines) => lines.iter().for_each(|l| println!("{l}")),
                Err(e) => fail(&e),
            }
            if watch && let Err(e) = app::watch(&from, &home) {
                fail(&e);
            }
        }
        Some("uninstall") => {
            app::uninstall(&paths::herdr_app_home());
        }
        _ => fail(USAGE),
    }
}

fn resolve_cli_dir(raw: &str) -> String {
    let expanded = paths::expand_tilde(raw.trim());
    let path = PathBuf::from(&expanded);
    if path.is_absolute() {
        return expanded;
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(&path).to_string_lossy().into_owned())
        .unwrap_or(expanded)
}

fn local_board_store() -> Arc<board::BoardStore> {
    board::BoardStore::new(
        paths::workspaces_json(),
        paths::machine_json(),
        Arc::new(|| {}),
    )
}

fn print_pretty(val: &impl serde::Serialize) {
    println!("{}", serde_json::to_string_pretty(val).unwrap_or_default());
}

fn finish_hub_reply(resp: Value) {
    if resp["ok"] == true {
        print_pretty(&resp);
    } else {
        fail(resp["error"].as_str().unwrap_or("failed"));
    }
}

fn actor_str(actor: board::Actor) -> &'static str {
    match actor {
        board::Actor::Human => "human",
        board::Actor::Agent => "agent",
    }
}

fn extract_actor_flags(
    args: &[String],
    has_hc_terminal: bool,
) -> Result<(board::Actor, Vec<String>), String> {
    let mut explicit: Option<board::Actor> = None;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let parsed = if arg == "--human" {
            i += 1;
            Some(board::Actor::Human)
        } else if arg == "--agent" {
            i += 1;
            Some(board::Actor::Agent)
        } else if arg == "--actor" {
            let Some(val) = args.get(i + 1) else {
                return Err("--actor requires \"human\" or \"agent\"".into());
            };
            i += 2;
            Some(board::Actor::parse(val)?)
        } else if let Some(val) = arg.strip_prefix("--actor=") {
            i += 1;
            Some(board::Actor::parse(val)?)
        } else {
            pos.push(args[i].clone());
            i += 1;
            None
        };
        if let Some(next_actor) = parsed {
            if let Some(prev) = explicit
                && prev != next_actor
            {
                return Err("conflicting actor flags (--human / --agent / --actor)".into());
            }
            explicit = Some(next_actor);
        }
    }
    if has_hc_terminal {
        if explicit == Some(board::Actor::Human) {
            return Err("cannot override actor to \"human\" while HC_TERMINAL_ID is set".into());
        }
        return Ok((board::Actor::Agent, pos));
    }
    Ok((explicit.unwrap_or(board::Actor::Human), pos))
}

fn extract_dry_run_flag(args: &[String]) -> (bool, Vec<String>) {
    let mut dry_run = false;
    let mut pos = Vec::new();
    for arg in args {
        if arg == "--dry-run" {
            dry_run = true;
        } else {
            pos.push(arg.clone());
        }
    }
    (dry_run, pos)
}

fn extract_run_hook_flag(args: &[String]) -> (bool, Vec<String>) {
    let mut run_hook = false;
    let mut pos = Vec::new();
    for arg in args {
        if arg == "--run-hook" {
            run_hook = true;
        } else {
            pos.push(arg.clone());
        }
    }
    (run_hook, pos)
}

fn load_json_arg(raw: &str) -> Result<Value, String> {
    let text = if let Some(path_raw) = raw.strip_prefix('@') {
        if path_raw == "-" {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("failed to read stdin: {e}"))?;
            buf
        } else {
            let expanded = paths::expand_tilde(path_raw.trim());
            std::fs::read_to_string(&expanded)
                .map_err(|e| format!("failed to read {expanded}: {e}"))?
        }
    } else {
        raw.to_string()
    };
    serde_json::from_str(&text).map_err(|e| format!("invalid JSON: {e}"))
}

fn extract_profile_flag(args: &[String]) -> (Option<String>, Vec<String>) {
    let mut profile = None;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--profile" {
            let Some(name) = args.get(i + 1) else {
                fail("--profile requires a profile name");
            };
            profile = Some(name.clone());
            i += 2;
        } else if let Some(name) = args[i].strip_prefix("--profile=") {
            profile = Some(name.to_string());
            i += 1;
        } else {
            pos.push(args[i].clone());
            i += 1;
        }
    }
    (profile, pos)
}

struct ParsedReportFlags {
    verdict: Option<String>,
    summary: Option<String>,
    sha: Option<String>,
    evidence_raw: Option<String>,
    summary_changed: Option<String>,
    summary_verified: Option<String>,
    summary_risk: Option<String>,
    pos: Vec<String>,
}

fn parse_report_flags(args: &[String]) -> Result<ParsedReportFlags, String> {
    let mut out = ParsedReportFlags {
        verdict: None,
        summary: None,
        sha: None,
        evidence_raw: None,
        summary_changed: None,
        summary_verified: None,
        summary_risk: None,
        pos: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--verdict" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--verdict requires pass|fail".into());
                };
                out.verdict = Some(v.clone());
                i += 2;
            }
            "--summary" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--summary requires text".into());
                };
                out.summary = Some(v.clone());
                i += 2;
            }
            "--sha" | "--head-sha" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--sha requires a commit SHA".into());
                };
                out.sha = Some(v.clone());
                i += 2;
            }
            "--evidence" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--evidence requires JSON or @file".into());
                };
                out.evidence_raw = Some(v.clone());
                i += 2;
            }
            "--changed" | "--summary-changed" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--changed requires text".into());
                };
                out.summary_changed = Some(v.clone());
                i += 2;
            }
            "--verified" | "--summary-verified" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--verified requires text".into());
                };
                out.summary_verified = Some(v.clone());
                i += 2;
            }
            "--risk" | "--summary-risk" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--risk requires text".into());
                };
                out.summary_risk = Some(v.clone());
                i += 2;
            }
            _ => {
                if let Some(v) = arg.strip_prefix("--verdict=") {
                    out.verdict = Some(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--summary=") {
                    out.summary = Some(v.to_string());
                } else if let Some(v) = arg
                    .strip_prefix("--sha=")
                    .or_else(|| arg.strip_prefix("--head-sha="))
                {
                    out.sha = Some(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--evidence=") {
                    out.evidence_raw = Some(v.to_string());
                } else if let Some(v) = arg
                    .strip_prefix("--changed=")
                    .or_else(|| arg.strip_prefix("--summary-changed="))
                {
                    out.summary_changed = Some(v.to_string());
                } else if let Some(v) = arg
                    .strip_prefix("--verified=")
                    .or_else(|| arg.strip_prefix("--summary-verified="))
                {
                    out.summary_verified = Some(v.to_string());
                } else if let Some(v) = arg
                    .strip_prefix("--risk=")
                    .or_else(|| arg.strip_prefix("--summary-risk="))
                {
                    out.summary_risk = Some(v.to_string());
                } else {
                    out.pos.push(args[i].clone());
                }
                i += 1;
            }
        }
    }
    Ok(out)
}

struct ParsedRevalidateFlags {
    sha: Option<String>,
    summary: Option<String>,
    evidence_raw: Option<String>,
    pos: Vec<String>,
}

fn parse_revalidate_flags(args: &[String]) -> Result<ParsedRevalidateFlags, String> {
    let mut out = ParsedRevalidateFlags {
        sha: None,
        summary: None,
        evidence_raw: None,
        pos: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--sha" | "--head-sha" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--sha requires a commit SHA".into());
                };
                out.sha = Some(v.clone());
                i += 2;
            }
            "--summary" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--summary requires text".into());
                };
                out.summary = Some(v.clone());
                i += 2;
            }
            "--evidence" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--evidence requires JSON or @file".into());
                };
                out.evidence_raw = Some(v.clone());
                i += 2;
            }
            _ => {
                if let Some(v) = arg
                    .strip_prefix("--sha=")
                    .or_else(|| arg.strip_prefix("--head-sha="))
                {
                    out.sha = Some(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--summary=") {
                    out.summary = Some(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--evidence=") {
                    out.evidence_raw = Some(v.to_string());
                } else {
                    out.pos.push(args[i].clone());
                }
                i += 1;
            }
        }
    }
    Ok(out)
}

struct ParsedRunFlags {
    tool: String,
    machine: Option<String>,
    pos: Vec<String>,
}

fn parse_run_flags(args: &[String]) -> Result<ParsedRunFlags, String> {
    let mut out = ParsedRunFlags {
        tool: String::from("claude"),
        machine: None,
        pos: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--tool" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--tool requires claude|codex|agy".into());
                };
                out.tool = v.clone();
                i += 2;
            }
            "--machine" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--machine requires a machine name".into());
                };
                out.machine = Some(v.clone());
                i += 2;
            }
            _ => {
                if let Some(v) = arg.strip_prefix("--tool=") {
                    out.tool = v.to_string();
                } else if let Some(v) = arg.strip_prefix("--machine=") {
                    out.machine = Some(v.to_string());
                } else {
                    out.pos.push(args[i].clone());
                }
                i += 1;
            }
        }
    }
    Ok(out)
}

struct ParsedLinkTerminalFlags {
    track_label: Option<String>,
    pos: Vec<String>,
}

fn parse_link_terminal_flags(args: &[String]) -> Result<ParsedLinkTerminalFlags, String> {
    let mut out = ParsedLinkTerminalFlags {
        track_label: None,
        pos: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--track" | "--track-label" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--track requires a track label".into());
                };
                out.track_label = Some(v.clone());
                i += 2;
            }
            _ => {
                if let Some(v) = arg
                    .strip_prefix("--track=")
                    .or_else(|| arg.strip_prefix("--track-label="))
                {
                    out.track_label = Some(v.to_string());
                } else {
                    out.pos.push(args[i].clone());
                }
                i += 1;
            }
        }
    }
    Ok(out)
}

struct ParsedModeFlags {
    coordinator: Option<String>,
    clear_coordinator: bool,
    pos: Vec<String>,
}

fn parse_mode_flags(args: &[String]) -> Result<ParsedModeFlags, String> {
    let mut out = ParsedModeFlags {
        coordinator: None,
        clear_coordinator: false,
        pos: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--clear-coordinator" {
            out.clear_coordinator = true;
            i += 1;
        } else if arg == "--coordinator" {
            let Some(v) = args.get(i + 1) else {
                return Err("--coordinator requires a terminal address".into());
            };
            out.coordinator = Some(v.clone());
            i += 2;
        } else if let Some(v) = arg.strip_prefix("--coordinator=") {
            out.coordinator = Some(v.to_string());
            i += 1;
        } else {
            out.pos.push(args[i].clone());
            i += 1;
        }
    }
    if out.clear_coordinator && out.coordinator.is_some() {
        return Err("cannot combine --coordinator and --clear-coordinator".into());
    }
    Ok(out)
}

struct ParsedAskFlags {
    from_terminal: Option<String>,
    pos: Vec<String>,
}

fn parse_ask_flags(
    args: &[String],
    env_hc_terminal: Option<&str>,
) -> Result<ParsedAskFlags, String> {
    let mut explicit_from: Option<String> = None;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--from" {
            let Some(v) = args.get(i + 1) else {
                return Err("--from requires a terminal address".into());
            };
            explicit_from = Some(v.clone());
            i += 2;
        } else if let Some(v) = arg.strip_prefix("--from=") {
            explicit_from = Some(v.to_string());
            i += 1;
        } else {
            pos.push(args[i].clone());
            i += 1;
        }
    }
    let from_terminal = explicit_from.or_else(|| {
        env_hc_terminal
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    Ok(ParsedAskFlags { from_terminal, pos })
}

struct ParsedReplyFlags {
    escalate_po: bool,
    pos: Vec<String>,
}

fn parse_reply_flags(args: &[String]) -> ParsedReplyFlags {
    let mut escalate_po = false;
    let mut pos = Vec::new();
    for arg in args {
        if arg == "--escalate" || arg == "--escalate-po" {
            escalate_po = true;
        } else {
            pos.push(arg.clone());
        }
    }
    ParsedReplyFlags { escalate_po, pos }
}

struct ParsedSpawnCoordFlags {
    tool: Option<String>,
    machine: Option<String>,
    pos: Vec<String>,
}

fn parse_spawn_coordinator_flags(args: &[String]) -> Result<ParsedSpawnCoordFlags, String> {
    let mut out = ParsedSpawnCoordFlags {
        tool: None,
        machine: None,
        pos: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--tool" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--tool requires claude|codex|agy".into());
                };
                out.tool = Some(v.clone());
                i += 2;
            }
            "--machine" => {
                let Some(v) = args.get(i + 1) else {
                    return Err("--machine requires a machine name".into());
                };
                out.machine = Some(v.clone());
                i += 2;
            }
            _ => {
                if let Some(v) = arg.strip_prefix("--tool=") {
                    out.tool = Some(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--machine=") {
                    out.machine = Some(v.to_string());
                } else {
                    out.pos.push(args[i].clone());
                }
                i += 1;
            }
        }
    }
    Ok(out)
}

fn send_offline_worker_message(
    store: &board::BoardStore,
    ws_id: &str,
    terminal: &str,
    text: &str,
) -> Result<(), String> {
    use board::autopilot::CoordinatorMessenger;
    let safe_term = board::validate_terminal_addr(terminal)?;
    let target_machine = store.local_checkout_for_ws(ws_id).and_then(|(_, root)| {
        let raw = std::fs::read_to_string(root.join(".flightdeck/project.json")).ok()?;
        let manifest: board::ProjectManifest = serde_json::from_str(&raw).ok()?;
        manifest
            .autopilot_machine
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });
    let cfg = machine::load_machine();
    let messenger = board::autopilot::HcCoordinatorMessenger::from_machine(&cfg);
    messenger.send_message(target_machine.as_deref(), &safe_term, text)
}

fn parse_set_state_repo_arg(args: &[String]) -> Result<Option<String>, String> {
    if args.len() != 1 {
        return Err("usage: flightdeck machine set-state-repo <url|--clear>".into());
    }
    let raw = args[0].as_str();
    if raw == "--clear" {
        Ok(None)
    } else if raw.starts_with("--") {
        Err(format!(
            "unknown option {raw:?} (usage: flightdeck machine set-state-repo <url|--clear>)"
        ))
    } else {
        Ok(Some(raw.to_string()))
    }
}

fn parse_set_max_swarms_arg(args: &[String]) -> Result<u32, String> {
    if args.len() != 1 {
        return Err("usage: flightdeck machine set-max-swarms <1..=12>".into());
    }
    args[0]
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("invalid max_swarms {:?} (expected integer 1..=12)", args[0]))
}

fn resolve_profile<'a>(
    cfg: &'a machine::MachineConfig,
    explicit: Option<&str>,
) -> Option<&'a machine::AuthProfile> {
    match explicit {
        Some(name) => Some(
            cfg.profiles
                .get(name)
                .unwrap_or_else(|| fail(&format!("unknown auth profile {name:?}"))),
        ),
        None => cfg.profiles.get("state"),
    }
}

fn cmd_board(args: &[String]) {
    match args.first().map(String::as_str) {
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
        }
        Some("detect") => {
            let dir = args
                .get(1)
                .map(|d| resolve_cli_dir(d))
                .unwrap_or_else(|| resolve_cli_dir("."));
            let req = json!({
                "op": "act",
                "action": "board.detect",
                "args": {"dir": dir},
            });
            if let Ok(v) = server::request_unix(&req) {
                if v["ok"] == true {
                    let report = if v["report"].is_null() {
                        &v
                    } else {
                        &v["report"]
                    };
                    print_pretty(report);
                } else {
                    fail(v["error"].as_str().unwrap_or("detect failed"));
                }
                return;
            }
            print_pretty(&board::detect_workspace(Path::new(&dir)));
        }
        Some("schema") => {
            let schema = server::request_unix(&json!({
                "op": "act",
                "action": "board.schema",
                "args": {},
            }))
            .ok()
            .filter(|v| v["ok"] == true)
            .map(|v| v["schema"].clone())
            .unwrap_or_else(board::board_schema_json);
            print_pretty(&schema);
        }
        Some("context") => {
            let Some(ws_id) = args.get(1) else {
                fail("usage: flightdeck board context <ws-id>");
            };
            let req = json!({
                "op": "act",
                "action": "board.context",
                "args": {"workspace_id": ws_id},
            });
            if let Ok(v) = server::request_unix(&req) {
                if v["ok"] == true {
                    print_pretty(&v["context"]);
                } else {
                    fail(v["error"].as_str().unwrap_or("context failed"));
                }
                return;
            }
            match local_board_store().workspace_context_json(ws_id) {
                Ok(ctx) => print_pretty(&ctx),
                Err(e) => fail(&e),
            }
        }
        Some("export") => {
            let Some(ws_id) = args.get(1) else {
                fail("usage: flightdeck board export <ws-id>");
            };
            let req = json!({
                "op": "act",
                "action": "board.export",
                "args": {"workspace_id": ws_id},
            });
            if let Ok(v) = server::request_unix(&req) {
                if v["ok"] == true {
                    print_pretty(&v["export"]);
                } else {
                    fail(v["error"].as_str().unwrap_or("export failed"));
                }
                return;
            }
            match local_board_store().export_workspace_json(ws_id) {
                Ok(exp) => print_pretty(&exp),
                Err(e) => fail(&e),
            }
        }
        Some("sync-state") => {
            if args.len() > 2 {
                fail("usage: flightdeck board sync-state [ws-id]");
            }
            let ws_id = args.get(1).map(|s| s.trim()).filter(|s| !s.is_empty());
            let req = json!({
                "op": "act",
                "action": "board.sync_state",
                "args": {"workspace_id": ws_id},
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            let store = local_board_store();
            if let Some(ws) = ws_id {
                match board::state_sync::sync_workspace_state(&store, ws) {
                    Ok(report) => {
                        if report.pushed > 0 {
                            board::state_sync::poke_peer_machines(&store, &report.workspace_id);
                        }
                        print_pretty(&json!({
                            "ok": true,
                            "report": &report,
                            "pulled": report.pulled,
                            "pushed": report.pushed,
                            "conflicts_rebased": report.conflicts_rebased,
                            "note": &report.note,
                        }));
                    }
                    Err(e) => fail(&e),
                }
            } else {
                let reports = board::state_sync::sync_all_state_repos(&store);
                let mut total_pulled = 0usize;
                let mut total_pushed = 0usize;
                let mut total_conflicts = 0usize;
                for rep in &reports {
                    total_pulled += rep.pulled;
                    total_pushed += rep.pushed;
                    total_conflicts += rep.conflicts_rebased;
                    if rep.pushed > 0 {
                        board::state_sync::poke_peer_machines(&store, &rep.workspace_id);
                    }
                }
                print_pretty(&json!({
                    "ok": true,
                    "reports": reports,
                    "pulled": total_pulled,
                    "pushed": total_pushed,
                    "conflicts_rebased": total_conflicts,
                }));
            }
        }
        Some("demo") => {
            let clear = args[1..].iter().any(|a| a == "--clear" || a == "clear");
            let unknown = args[1..].iter().any(|a| a != "--clear" && a != "clear");
            if unknown {
                fail("usage: flightdeck board demo [--clear]");
            }
            if clear {
                let req = json!({"op": "act", "action": "board.clear_demo", "args": {}});
                if let Ok(v) = server::request_unix(&req) {
                    finish_hub_reply(v);
                    return;
                }
                match local_board_store().clear_demo() {
                    Ok(()) => print_pretty(&json!({"ok": true, "note": "Cleared demo board"})),
                    Err(e) => fail(&e),
                }
            } else {
                let req = json!({"op": "act", "action": "board.init_demo", "args": {}});
                if let Ok(v) = server::request_unix(&req) {
                    finish_hub_reply(v);
                    return;
                }
                match local_board_store().init_demo() {
                    Ok(workspaces) => print_pretty(&json!({"ok": true, "workspaces": workspaces})),
                    Err(e) => fail(&e),
                }
            }
        }
        Some("patch") => {
            let (actor, rest) =
                extract_actor_flags(&args[1..], std::env::var_os("HC_TERMINAL_ID").is_some())
                    .unwrap_or_else(|e| fail(&e));
            let (dry_run, pos) = extract_dry_run_flag(&rest);
            let (Some(ws_id), Some(raw_json)) = (pos.first(), pos.get(1)) else {
                fail("usage: flightdeck board patch <ws-id> <json|@file> [--dry-run]");
            };
            let patch_val = load_json_arg(raw_json).unwrap_or_else(|e| fail(&e));
            let req = json!({
                "op": "act",
                "action": "board.patch_project",
                "args": {
                    "workspace_id": ws_id,
                    "patch": patch_val,
                    "dry_run": dry_run,
                    "actor": actor_str(actor),
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            let patch: board::ProjectPatch = serde_json::from_value(patch_val)
                .unwrap_or_else(|e| fail(&format!("invalid patch: {e}")));
            match local_board_store().patch_project(ws_id, patch, dry_run, actor) {
                Ok(manifest) => print_pretty(&json!({
                    "ok": true,
                    "manifest": manifest,
                    "dry_run": dry_run,
                })),
                Err(e) => fail(&e),
            }
        }
        Some("columns-set") => {
            let (actor, rest) =
                extract_actor_flags(&args[1..], std::env::var_os("HC_TERMINAL_ID").is_some())
                    .unwrap_or_else(|e| fail(&e));
            let (dry_run, pos) = extract_dry_run_flag(&rest);
            let (Some(ws_id), Some(raw_json)) = (pos.first(), pos.get(1)) else {
                fail("usage: flightdeck board columns-set <ws-id> <json|@file> [--dry-run]");
            };
            let parsed = load_json_arg(raw_json).unwrap_or_else(|e| fail(&e));
            let columns_val = if parsed.is_array() {
                parsed
            } else if parsed.is_object() && parsed["columns"].is_array() {
                parsed["columns"].clone()
            } else {
                fail("columns JSON must be an array or an object with a \"columns\" array");
            };
            let req = json!({
                "op": "act",
                "action": "board.save_columns",
                "args": {
                    "workspace_id": ws_id,
                    "columns": columns_val,
                    "dry_run": dry_run,
                    "actor": actor_str(actor),
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            let cols: Vec<board::ColumnDef> = serde_json::from_value(columns_val)
                .unwrap_or_else(|e| fail(&format!("invalid columns: {e}")));
            match local_board_store().save_columns_checked(ws_id, cols, dry_run, actor) {
                Ok(saved) => print_pretty(&json!({
                    "ok": true,
                    "columns": saved,
                    "dry_run": dry_run,
                })),
                Err(e) => fail(&e),
            }
        }
        Some("init") => {
            let preset = args.get(1).map(String::as_str).unwrap_or("default");
            let dir = args
                .get(2)
                .map(|d| resolve_cli_dir(d))
                .unwrap_or_else(|| resolve_cli_dir("."));
            let name = args.get(3).map(String::as_str);
            let req = json!({
                "op": "act",
                "action": "board.init",
                "args": {"dir": dir, "preset": preset, "name": name},
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().init_and_register(Path::new(&dir), preset, name, None) {
                Ok(manifest) => print_pretty(&manifest),
                Err(e) => fail(&e),
            }
        }
        Some("register") => {
            let Some(raw_dir) = args.get(1) else {
                fail("usage: flightdeck board register <dir>");
            };
            let dir = resolve_cli_dir(raw_dir);
            let req = json!({
                "op": "act",
                "action": "board.register",
                "args": {"dir": dir},
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().register_workspace(Path::new(&dir)) {
                Ok(entry) => print_pretty(&entry),
                Err(e) => fail(&e),
            }
        }
        Some("register-remote") => {
            let (Some(machine_name), Some(remote_ws_id), Some(remote_root)) =
                (args.get(1), args.get(2), args.get(3))
            else {
                fail(
                    "usage: flightdeck board register-remote <machine> <remote-ws-id> <remote-root> [local-id]",
                );
            };
            let local_id = args.get(4).map(String::as_str);
            let req = json!({
                "op": "act",
                "action": "board.register_remote",
                "args": {
                    "machine": machine_name,
                    "remote_ws_id": remote_ws_id,
                    "remote_root": remote_root,
                    "local_id": local_id,
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().register_remote_workspace(
                machine_name,
                remote_ws_id,
                remote_root,
                local_id,
            ) {
                Ok(entry) => print_pretty(&json!({
                    "ok": true,
                    "workspace_id": entry.id,
                    "workspace": entry,
                })),
                Err(e) => fail(&e),
            }
        }
        Some("list") | None => {
            let state = server::request_unix(&json!({"op": "board_state"}))
                .ok()
                .filter(|v| v["ok"] == true)
                .map(|v| v["value"].clone())
                .unwrap_or_else(|| local_board_store().view_json());
            print_pretty(&state);
        }
        Some("create") => {
            let mut col = None;
            let mut id = None;
            let mut body = None;
            let mut scopes = Vec::new();
            let mut pos = Vec::new();
            let mut i = 1;
            while i < args.len() {
                let arg = args[i].as_str();
                match arg {
                    "--col" => {
                        let Some(v) = args.get(i + 1) else {
                            fail("--col requires a column id");
                        };
                        col = Some(v.clone());
                        i += 2;
                    }
                    "--id" => {
                        let Some(v) = args.get(i + 1) else {
                            fail("--id requires a card id");
                        };
                        id = Some(v.clone());
                        i += 2;
                    }
                    "--body" => {
                        let Some(v) = args.get(i + 1) else {
                            fail("--body requires text");
                        };
                        body = Some(v.clone());
                        i += 2;
                    }
                    "--scope" | "--scopes" => {
                        let Some(v) = args.get(i + 1) else {
                            fail("--scope requires comma-separated scopes");
                        };
                        for item in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                            scopes.push(item.to_string());
                        }
                        i += 2;
                    }
                    _ => {
                        if let Some(v) = arg.strip_prefix("--col=") {
                            col = Some(v.to_string());
                        } else if let Some(v) = arg.strip_prefix("--id=") {
                            id = Some(v.to_string());
                        } else if let Some(v) = arg.strip_prefix("--body=") {
                            body = Some(v.to_string());
                        } else if let Some(v) = arg
                            .strip_prefix("--scope=")
                            .or_else(|| arg.strip_prefix("--scopes="))
                        {
                            for item in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                                scopes.push(item.to_string());
                            }
                        } else {
                            pos.push(args[i].clone());
                        }
                        i += 1;
                    }
                }
            }
            let (Some(ws_id), Some(title)) = (pos.first(), pos.get(1)) else {
                fail(
                    "usage: flightdeck board create <ws-id> <title> [--col <col>] [--id <id>] [--scope <a,b>] [--body <text>]",
                );
            };
            let req = json!({
                "op": "act",
                "action": "board.create_card",
                "args": {
                    "workspace_id": ws_id,
                    "id": id,
                    "title": title,
                    "col": col,
                    "scopes": scopes,
                    "body": body,
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().create_card(
                ws_id,
                id.as_deref(),
                title,
                col.as_deref(),
                scopes,
                body.as_deref(),
            ) {
                Ok(card) => print_pretty(&card),
                Err(e) => fail(&e),
            }
        }
        Some("batch") => {
            let mut ws_flag = None;
            let mut pos = Vec::new();
            let mut i = 1;
            while i < args.len() {
                let arg = args[i].as_str();
                if arg == "--workspace" || arg == "-w" {
                    let Some(v) = args.get(i + 1) else {
                        fail("--workspace requires a workspace id");
                    };
                    ws_flag = Some(v.clone());
                    i += 2;
                } else if let Some(v) = arg.strip_prefix("--workspace=") {
                    ws_flag = Some(v.to_string());
                    i += 1;
                } else {
                    pos.push(args[i].clone());
                    i += 1;
                }
            }
            let (ws_id, raw_json) = match ws_flag {
                Some(ws) => {
                    let Some(raw) = pos.first() else {
                        fail("usage: flightdeck board batch <ws-id> <json|@file>");
                    };
                    (ws, raw.as_str())
                }
                None => {
                    let (Some(ws), Some(raw)) = (pos.first(), pos.get(1)) else {
                        fail("usage: flightdeck board batch <ws-id> <json|@file>");
                    };
                    (ws.clone(), raw.as_str())
                }
            };
            let parsed = load_json_arg(raw_json).unwrap_or_else(|e| fail(&e));
            let items_val = if parsed.is_array() {
                parsed
            } else if parsed.is_object() && parsed["items"].is_array() {
                parsed["items"].clone()
            } else {
                fail("batch JSON must be an array or an object with an \"items\" array");
            };
            let req = json!({
                "op": "act",
                "action": "board.create_batch",
                "args": {
                    "workspace_id": ws_id,
                    "items": items_val,
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            let items: Vec<board::BatchCardInput> = serde_json::from_value(items_val)
                .unwrap_or_else(|e| fail(&format!("invalid batch items: {e}")));
            match local_board_store().create_cards_batch(&ws_id, items) {
                Ok(cards) => {
                    let count = cards.len();
                    print_pretty(&json!({
                        "ok": true,
                        "cards": cards,
                        "count": count,
                    }));
                }
                Err(e) => fail(&e),
            }
        }
        Some("report") => {
            let parsed = parse_report_flags(&args[1..]).unwrap_or_else(|e| fail(&e));
            let (Some(ws_id), Some(card_id), Some(verdict)) =
                (parsed.pos.first(), parsed.pos.get(1), parsed.verdict)
            else {
                fail(
                    "usage: flightdeck board report <ws-id> <card-id> --verdict pass|fail [--summary <text>] [--sha <hex>] [--evidence <json|@file>] [--changed <text>] [--verified <text>] [--risk <text>]",
                );
            };
            let evidence_val = parsed
                .evidence_raw
                .as_deref()
                .map(|raw| load_json_arg(raw).unwrap_or_else(|e| fail(&e)));
            let req = json!({
                "op": "act",
                "action": "board.report_result",
                "args": {
                    "workspace_id": ws_id,
                    "card_id": card_id,
                    "verdict": verdict,
                    "summary": parsed.summary,
                    "head_sha": parsed.sha,
                    "evidence": evidence_val,
                    "summary_changed": parsed.summary_changed,
                    "summary_verified": parsed.summary_verified,
                    "summary_risk": parsed.summary_risk,
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            let evidence = evidence_val.map(|v| {
                serde_json::from_value::<Vec<board::EvidenceBadge>>(v)
                    .unwrap_or_else(|e| fail(&format!("invalid evidence: {e}")))
            });
            let report = board::WorkerReport {
                verdict,
                summary: parsed.summary,
                head_sha: parsed.sha,
                evidence,
                summary_changed: parsed.summary_changed,
                summary_verified: parsed.summary_verified,
                summary_risk: parsed.summary_risk,
            };
            match local_board_store().report_worker_result(ws_id, card_id, report) {
                Ok(card) => print_pretty(&json!({
                    "ok": true,
                    "card_id": card.id,
                    "col": card.col,
                    "card": card,
                })),
                Err(e) => fail(&e),
            }
        }
        Some("move") => {
            let (actor, pos) =
                extract_actor_flags(&args[1..], std::env::var_os("HC_TERMINAL_ID").is_some())
                    .unwrap_or_else(|e| fail(&e));
            let (Some(ws_id), Some(card_id), Some(to_col)) = (pos.first(), pos.get(1), pos.get(2))
            else {
                fail(
                    "usage: flightdeck board move <ws-id> <card-id> <col> [--actor human|agent] [--human] [--agent]",
                );
            };
            let req = json!({
                "op": "act",
                "action": "board.move_card",
                "args": {
                    "workspace_id": ws_id,
                    "card_id": card_id,
                    "to_col": to_col,
                    "actor": actor_str(actor),
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().move_card_as(ws_id, card_id, to_col, actor) {
                Ok(card) => print_pretty(&card),
                Err(e) => fail(&e),
            }
        }
        Some("approve") => {
            let (actor, rest) =
                extract_actor_flags(&args[1..], std::env::var_os("HC_TERMINAL_ID").is_some())
                    .unwrap_or_else(|e| fail(&e));
            let (run_hook, pos) = extract_run_hook_flag(&rest);
            let (Some(ws_id), Some(card_id)) = (pos.first(), pos.get(1)) else {
                fail(
                    "usage: flightdeck board approve <ws-id> <card-id> [decision=idx...] [--run-hook] [--actor human|agent] [--human] [--agent]",
                );
            };
            let mut decisions = HashMap::new();
            for pair in &pos[2..] {
                let Some((k, v)) = pair.split_once('=') else {
                    fail(&format!(
                        "invalid decision pick {pair:?} (expected id=index)"
                    ));
                };
                let idx = v
                    .parse::<usize>()
                    .unwrap_or_else(|_| fail(&format!("invalid decision index {v:?} for {k:?}")));
                decisions.insert(k.to_string(), idx);
            }
            let req = json!({
                "op": "act",
                "action": "board.approve_card",
                "args": {
                    "workspace_id": ws_id,
                    "card_id": card_id,
                    "decisions": decisions,
                    "actor": actor_str(actor),
                    "run_hook": run_hook,
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store()
                .approve_card_with_hook(ws_id, card_id, decisions, actor, run_hook)
            {
                Ok((card, hook_result)) => {
                    let mut out = json!({
                        "ok": true,
                        "card_id": card.id,
                        "col": card.col,
                        "card": card,
                    });
                    if let Some(hr) = hook_result
                        && let Some(obj) = out.as_object_mut()
                    {
                        obj.insert(
                            "hook_result".into(),
                            serde_json::to_value(hr).unwrap_or(Value::Null),
                        );
                    }
                    print_pretty(&out);
                }
                Err(e) => fail(&e),
            }
        }
        Some("bounce") => {
            let (Some(ws_id), Some(card_id)) = (args.get(1), args.get(2)) else {
                fail("usage: flightdeck board bounce <ws-id> <card-id> [note]");
            };
            let note = (args.len() > 3).then(|| args[3..].join(" "));
            let req = json!({
                "op": "act",
                "action": "board.bounce_card",
                "args": {"workspace_id": ws_id, "card_id": card_id, "note": note},
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().bounce_card(ws_id, card_id, note.as_deref()) {
                Ok(card) => print_pretty(&card),
                Err(e) => fail(&e),
            }
        }
        Some("revalidate") => {
            let parsed = parse_revalidate_flags(&args[1..]).unwrap_or_else(|e| fail(&e));
            let (Some(ws_id), Some(card_id)) = (parsed.pos.first(), parsed.pos.get(1)) else {
                fail(
                    "usage: flightdeck board revalidate <ws-id> <card-id> [--sha <sha>] [--summary <text>] [--evidence <json|@file>]",
                );
            };
            let evidence_val = parsed
                .evidence_raw
                .as_deref()
                .map(|raw| load_json_arg(raw).unwrap_or_else(|e| fail(&e)));
            let req = json!({
                "op": "act",
                "action": "board.revalidate_card",
                "args": {
                    "workspace_id": ws_id,
                    "card_id": card_id,
                    "head_sha": parsed.sha,
                    "evidence": evidence_val,
                    "summary": parsed.summary,
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            let evidence = evidence_val.map(|v| {
                serde_json::from_value::<Vec<board::EvidenceBadge>>(v)
                    .unwrap_or_else(|e| fail(&format!("invalid evidence: {e}")))
            });
            match local_board_store().revalidate_card_opt(
                ws_id,
                card_id,
                parsed.sha.as_deref(),
                evidence,
                parsed.summary.as_deref(),
            ) {
                Ok(card) => print_pretty(&card),
                Err(e) => fail(&e),
            }
        }
        Some("resume") => {
            let (actor, pos) =
                extract_actor_flags(&args[1..], std::env::var_os("HC_TERMINAL_ID").is_some())
                    .unwrap_or_else(|e| fail(&e));
            let (Some(ws_id), Some(card_id)) = (pos.first(), pos.get(1)) else {
                fail("usage: flightdeck board resume <ws-id> <card-id>");
            };
            let req = json!({
                "op": "act",
                "action": "board.resume_card",
                "args": {
                    "workspace_id": ws_id,
                    "card_id": card_id,
                    "actor": actor_str(actor),
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().resume_card(ws_id, card_id, actor) {
                Ok(card) => print_pretty(&card),
                Err(e) => fail(&e),
            }
        }
        Some("delete") => {
            let (actor, pos) =
                extract_actor_flags(&args[1..], std::env::var_os("HC_TERMINAL_ID").is_some())
                    .unwrap_or_else(|e| fail(&e));
            if pos.len() != 2 {
                fail("usage: flightdeck board delete <ws-id> <card-id> [--actor human|agent]");
            }
            let (ws_id, card_id) = (&pos[0], &pos[1]);
            let req = json!({
                "op": "act",
                "action": "board.delete_card",
                "args": {
                    "workspace_id": ws_id,
                    "card_id": card_id,
                    "actor": actor_str(actor),
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().delete_card(ws_id, card_id, actor) {
                Ok(()) => print_pretty(&json!({
                    "ok": true,
                    "card_id": card_id,
                    "note": format!("Deleted {card_id}"),
                })),
                Err(e) => fail(&e),
            }
        }
        Some("mode") => {
            let (actor, rest) =
                extract_actor_flags(&args[1..], std::env::var_os("HC_TERMINAL_ID").is_some())
                    .unwrap_or_else(|e| fail(&e));
            let parsed = parse_mode_flags(&rest).unwrap_or_else(|e| fail(&e));
            let (Some(ws_id), Some(mode_raw)) = (parsed.pos.first(), parsed.pos.get(1)) else {
                fail(
                    "usage: flightdeck board mode <ws-id> observer|coordinator|autopilot [--coordinator <term>|--clear-coordinator] [--actor human|agent]",
                );
            };
            if parsed.pos.len() > 2 {
                fail(
                    "usage: flightdeck board mode <ws-id> observer|coordinator|autopilot [--coordinator <term>|--clear-coordinator] [--actor human|agent]",
                );
            }
            let mode = board::OrchestrationMode::parse(mode_raw).unwrap_or_else(|e| fail(&e));
            let mut req_args = json!({
                "workspace_id": ws_id,
                "mode": mode.as_str(),
                "actor": actor_str(actor),
            });
            if parsed.clear_coordinator {
                req_args["clear_coordinator"] = json!(true);
            } else if let Some(ref term) = parsed.coordinator {
                req_args["coordinator_terminal"] = json!(term);
            }
            let req = json!({
                "op": "act",
                "action": "board.set_mode",
                "args": req_args,
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            let coord_opt = if parsed.clear_coordinator {
                Some(None)
            } else {
                parsed.coordinator.map(Some)
            };
            match local_board_store().set_orchestration_mode(ws_id, mode, coord_opt, actor) {
                Ok(manifest) => {
                    let eff_mode = board::effective_orchestration_mode(&manifest);
                    print_pretty(&json!({
                        "ok": true,
                        "mode": eff_mode.as_str(),
                        "orchestration_mode": eff_mode.as_str(),
                        "autopilot": manifest.autopilot,
                        "coordinator_terminal": manifest.coordinator_terminal,
                        "manifest": manifest,
                    }));
                }
                Err(e) => fail(&e),
            }
        }
        Some("ask") => {
            let env_term = std::env::var("HC_TERMINAL_ID").ok();
            let parsed =
                parse_ask_flags(&args[1..], env_term.as_deref()).unwrap_or_else(|e| fail(&e));
            let (Some(ws_id), Some(card_id)) = (parsed.pos.first(), parsed.pos.get(1)) else {
                fail("usage: flightdeck board ask <ws-id> <card-id> <question> [--from <term>]");
            };
            let question = parsed.pos[2..].join(" ");
            if question.trim().is_empty() {
                fail("usage: flightdeck board ask <ws-id> <card-id> <question> [--from <term>]");
            }
            let req = json!({
                "op": "act",
                "action": "board.ask",
                "args": {
                    "workspace_id": ws_id,
                    "card_id": card_id,
                    "question": question,
                    "from_terminal": parsed.from_terminal,
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().ask_coordinator(
                ws_id,
                card_id,
                &question,
                parsed.from_terminal.as_deref(),
            ) {
                Ok(ask) => print_pretty(&json!({
                    "ok": true,
                    "ask_id": ask.id,
                    "ask": ask,
                    "card_id": card_id,
                })),
                Err(e) => fail(&e),
            }
        }
        Some("reply") => {
            let parsed = parse_reply_flags(&args[1..]);
            let (Some(ws_id), Some(card_id), Some(ask_id)) =
                (parsed.pos.first(), parsed.pos.get(1), parsed.pos.get(2))
            else {
                fail(
                    "usage: flightdeck board reply <ws-id> <card-id> <ask-id> [answer] [--escalate]",
                );
            };
            let answer = if parsed.pos.len() > 3 {
                parsed.pos[3..].join(" ")
            } else {
                String::new()
            };
            if answer.trim().is_empty() && !parsed.escalate_po {
                fail(
                    "usage: flightdeck board reply <ws-id> <card-id> <ask-id> [answer] [--escalate]",
                );
            }
            let req = json!({
                "op": "act",
                "action": "board.reply",
                "args": {
                    "workspace_id": ws_id,
                    "card_id": card_id,
                    "ask_id": ask_id,
                    "answer": answer,
                    "escalate_po": parsed.escalate_po,
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            let store = local_board_store();
            match store.reply_worker(ws_id, card_id, ask_id, &answer, parsed.escalate_po) {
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
                        match send_offline_worker_message(&store, ws_id, term, &msg) {
                            Ok(()) => delivered = true,
                            Err(e) => delivery_error = Some(e),
                        }
                    }
                    let mut out = json!({
                        "ok": true,
                        "card_id": card.id,
                        "card": card,
                        "terminal": terminal_opt,
                        "delivered": delivered,
                    });
                    if let Some(err) = delivery_error
                        && let Some(obj) = out.as_object_mut()
                    {
                        obj.insert("delivery_error".into(), json!(err));
                    }
                    print_pretty(&out);
                }
                Err(e) => fail(&e),
            }
        }
        Some("followup") => {
            let (actor, pos) =
                extract_actor_flags(&args[1..], std::env::var_os("HC_TERMINAL_ID").is_some())
                    .unwrap_or_else(|e| fail(&e));
            let (Some(ws_id), Some(card_id)) = (pos.first(), pos.get(1)) else {
                fail(
                    "usage: flightdeck board followup <ws-id> <card-id> <feedback> [--actor human|agent]",
                );
            };
            let feedback = pos[2..].join(" ");
            if feedback.trim().is_empty() {
                fail(
                    "usage: flightdeck board followup <ws-id> <card-id> <feedback> [--actor human|agent]",
                );
            }
            let req = json!({
                "op": "act",
                "action": "board.followup",
                "args": {
                    "workspace_id": ws_id,
                    "card_id": card_id,
                    "feedback": feedback,
                    "actor": actor_str(actor),
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            let store = local_board_store();
            match store.followup_worker(ws_id, card_id, &feedback, actor) {
                Ok((card, terminal_opt)) => {
                    let mut delivered = false;
                    let mut delivery_error: Option<String> = None;
                    if let Some(ref term) = terminal_opt {
                        let msg =
                            format!("[flightdeck] Follow-up ({}): {}", card.id, feedback.trim());
                        match send_offline_worker_message(&store, ws_id, term, &msg) {
                            Ok(()) => delivered = true,
                            Err(e) => delivery_error = Some(e),
                        }
                    }
                    let mut out = json!({
                        "ok": true,
                        "card_id": card.id,
                        "card": card,
                        "terminal": terminal_opt,
                        "delivered": delivered,
                    });
                    if let Some(err) = delivery_error
                        && let Some(obj) = out.as_object_mut()
                    {
                        obj.insert("delivery_error".into(), json!(err));
                    }
                    print_pretty(&out);
                }
                Err(e) => fail(&e),
            }
        }
        Some("inbox") => {
            let Some(ws_id) = args.get(1) else {
                fail("usage: flightdeck board inbox <ws-id>");
            };
            let req = json!({
                "op": "act",
                "action": "board.inbox",
                "args": {"workspace_id": ws_id},
            });
            if let Ok(v) = server::request_unix(&req) {
                if v["ok"] == true {
                    print_pretty(&v["events"]);
                } else {
                    fail(v["error"].as_str().unwrap_or("inbox failed"));
                }
                return;
            }
            match local_board_store().list_coord_inbox(ws_id) {
                Ok(events) => print_pretty(&events),
                Err(e) => fail(&e),
            }
        }
        Some("spawn-coordinator") => {
            let parsed = parse_spawn_coordinator_flags(&args[1..]).unwrap_or_else(|e| fail(&e));
            let Some(ws_id) = parsed.pos.first() else {
                fail(
                    "usage: flightdeck board spawn-coordinator <ws-id> [--tool claude|codex|agy] [--machine <m>]",
                );
            };
            let req = json!({
                "op": "act",
                "action": "board.spawn_coordinator",
                "args": {
                    "workspace_id": ws_id,
                    "tool": parsed.tool,
                    "machine": parsed.machine,
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().spawn_coordinator_plan(
                ws_id,
                parsed.tool.as_deref(),
                parsed.machine.as_deref(),
            ) {
                Ok(plan) => print_pretty(&json!({
                    "ok": true,
                    "plan": &plan,
                    "run": &plan,
                })),
                Err(e) => fail(&e),
            }
        }
        Some("autopilot") => {
            let (actor, rest) =
                extract_actor_flags(&args[1..], std::env::var_os("HC_TERMINAL_ID").is_some())
                    .unwrap_or_else(|e| fail(&e));
            let (dry_run, pos) = extract_dry_run_flag(&rest);
            let (ws_id, mode) = if pos.len() == 1 && pos[0] == "tick" {
                (None, "tick")
            } else if let (Some(ws), Some(m)) = (pos.first(), pos.get(1)) {
                (Some(ws.as_str()), m.as_str())
            } else {
                fail(
                    "usage: flightdeck board autopilot <ws-id> on|off|tick [--dry-run] [--actor human|agent]",
                );
            };
            match mode {
                "on" | "off" => {
                    let Some(ws_id) = ws_id else {
                        fail(
                            "usage: flightdeck board autopilot <ws-id> on|off|tick [--dry-run] [--actor human|agent]",
                        );
                    };
                    let enabled = mode == "on";
                    let req = json!({
                        "op": "act",
                        "action": "board.autopilot_set",
                        "args": {
                            "workspace_id": ws_id,
                            "enabled": enabled,
                            "actor": actor_str(actor),
                        },
                    });
                    if let Ok(v) = server::request_unix(&req) {
                        finish_hub_reply(v);
                        return;
                    }
                    match local_board_store().set_autopilot(ws_id, enabled, actor) {
                        Ok(manifest) => print_pretty(&json!({
                            "ok": true,
                            "mode": board::effective_orchestration_mode(&manifest).as_str(),
                            "autopilot": manifest.autopilot,
                            "manifest": manifest,
                        })),
                        Err(e) => fail(&e),
                    }
                }
                "tick" => {
                    let req = json!({
                        "op": "act",
                        "action": "board.autopilot_tick",
                        "args": {
                            "workspace_id": ws_id,
                            "dry_run": dry_run,
                        },
                    });
                    if let Ok(v) = server::request_unix(&req) {
                        finish_hub_reply(v);
                        return;
                    }
                    let cfg = machine::load_machine();
                    let executor = board::autopilot::HcDispatchExecutor::from_machine(&cfg);
                    match local_board_store().autopilot_tick(ws_id, dry_run, &executor) {
                        Ok(plans) => print_pretty(&json!({
                            "ok": true,
                            "plans": plans,
                            "dry_run": dry_run,
                        })),
                        Err(e) => fail(&e),
                    }
                }
                _ => fail(
                    "usage: flightdeck board autopilot <ws-id> on|off|tick [--dry-run] [--actor human|agent]",
                ),
            }
        }
        Some("sync-gh") => {
            let (dry_run, pos) = extract_dry_run_flag(&args[1..]);
            let Some(ws_id) = pos.first() else {
                fail("usage: flightdeck board sync-gh <ws-id> [--dry-run]");
            };
            let req = json!({
                "op": "act",
                "action": "board.sync_gh",
                "args": {
                    "workspace_id": ws_id,
                    "dry_run": dry_run,
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().sync_workspace_gh(ws_id, dry_run) {
                Ok(report) => print_pretty(&json!({
                    "ok": true,
                    "report": report,
                    "dry_run": dry_run,
                })),
                Err(e) => fail(&e),
            }
        }
        Some("run") => {
            let parsed = parse_run_flags(&args[1..]).unwrap_or_else(|e| fail(&e));
            let (Some(ws_id), Some(card_id)) = (parsed.pos.first(), parsed.pos.get(1)) else {
                fail(
                    "usage: flightdeck board run <ws-id> <card-id> [--tool claude|codex|agy] [--machine <name>]",
                );
            };
            let req = json!({
                "op": "act",
                "action": "board.prepare_run",
                "args": {
                    "workspace_id": ws_id,
                    "card_id": card_id,
                    "tool": parsed.tool,
                    "machine": parsed.machine,
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().prepare_run_agent(
                ws_id,
                card_id,
                &parsed.tool,
                parsed.machine.as_deref(),
            ) {
                Ok((card, plan)) => print_pretty(&json!({
                    "ok": true,
                    "card_id": card.id,
                    "card": card,
                    "run": &plan,
                    "plan": &plan,
                })),
                Err(e) => fail(&e),
            }
        }
        Some("link-terminal") => {
            let parsed = parse_link_terminal_flags(&args[1..]).unwrap_or_else(|e| fail(&e));
            let (Some(ws_id), Some(card_id), Some(terminal)) =
                (parsed.pos.first(), parsed.pos.get(1), parsed.pos.get(2))
            else {
                fail(
                    "usage: flightdeck board link-terminal <ws-id> <card-id> <terminal> [--track <label>]",
                );
            };
            let req = json!({
                "op": "act",
                "action": "board.link_terminal",
                "args": {
                    "workspace_id": ws_id,
                    "card_id": card_id,
                    "terminal": terminal,
                    "track_label": parsed.track_label,
                },
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().link_terminal(
                ws_id,
                card_id,
                terminal,
                parsed.track_label.as_deref(),
            ) {
                Ok(card) => print_pretty(&card),
                Err(e) => fail(&e),
            }
        }
        Some("overlaps") => {
            let Some(ws_id) = args.get(1) else {
                fail("usage: flightdeck board overlaps <ws-id>");
            };
            let req = json!({
                "op": "act",
                "action": "board.scan_overlaps",
                "args": {"workspace_id": ws_id},
            });
            if let Ok(v) = server::request_unix(&req) {
                finish_hub_reply(v);
                return;
            }
            match local_board_store().scan_overlaps(ws_id) {
                Ok(overlaps) => print_pretty(&overlaps),
                Err(e) => fail(&e),
            }
        }
        Some("claim") => {
            let (profile_name, pos) = extract_profile_flag(&args[1..]);
            let (Some(state_repo), Some(claim_key)) = (pos.first(), pos.get(1)) else {
                fail(
                    "usage: flightdeck board claim <state-repo> <claim-key> [ttl-secs] [--profile <name>]",
                );
            };
            let ttl_secs = match pos.get(2) {
                Some(raw) => raw
                    .parse::<u64>()
                    .unwrap_or_else(|_| fail(&format!("invalid ttl-secs {raw:?}"))),
                None => 900,
            };
            let cfg = machine::load_machine();
            let profile = resolve_profile(&cfg, profile_name.as_deref());
            let repo_url = paths::expand_tilde(state_repo);
            match board_ops::claim_state_ref(
                &repo_url,
                claim_key,
                &cfg.machine_id,
                ttl_secs,
                paths::now_ms(),
                profile,
            ) {
                Ok(oid) => print_pretty(&json!({
                    "ok": true,
                    "claim_key": claim_key,
                    "machine_id": cfg.machine_id,
                    "ttl_secs": ttl_secs,
                    "oid": oid,
                })),
                Err(e) => fail(&e),
            }
        }
        Some("release") => {
            let (profile_name, pos) = extract_profile_flag(&args[1..]);
            let (Some(state_repo), Some(claim_key)) = (pos.first(), pos.get(1)) else {
                fail("usage: flightdeck board release <state-repo> <claim-key> [--profile <name>]");
            };
            let cfg = machine::load_machine();
            let profile = resolve_profile(&cfg, profile_name.as_deref());
            let repo_url = paths::expand_tilde(state_repo);
            match board_ops::release_state_ref(&repo_url, claim_key, &cfg.machine_id, profile) {
                Ok(()) => print_pretty(&json!({
                    "ok": true,
                    "claim_key": claim_key,
                    "machine_id": cfg.machine_id,
                })),
                Err(e) => fail(&e),
            }
        }
        Some("commit-trunk") => {
            if args.len() < 4 {
                fail(
                    "usage: flightdeck board commit-trunk <repo-dir> <message> <path1> [path2...]",
                );
            }
            let repo_dir = resolve_cli_dir(&args[1]);
            let message = &args[2];
            let leased_paths: Vec<String> = args[3..].to_vec();
            match board_ops::commit_scoped_trunk(Path::new(&repo_dir), &leased_paths, message) {
                Ok(sha) => print_pretty(&json!({
                    "ok": true,
                    "sha": sha,
                    "paths": leased_paths,
                })),
                Err(e) => fail(&e),
            }
        }
        _ => fail(USAGE),
    }
}

fn cmd_machine(args: &[String]) {
    match args.first().map(String::as_str) {
        Some("show") | None => {
            let cfg = machine::load_machine();
            let mut val = serde_json::to_value(&cfg).unwrap_or_else(|_| json!({}));
            if let Some(obj) = val.as_object_mut() {
                obj.insert("heavy_locked".into(), json!(machine::is_heavy_locked(&cfg)));
            }
            print_pretty(&val);
        }
        Some("init") => {
            let path = paths::machine_json();
            if path.exists() {
                let cfg = machine::load_machine();
                println!("exists {} ({})", path.display(), cfg.machine_id);
                return;
            }
            let cfg = machine::MachineConfig::default();
            if let Err(e) = machine::save_machine(&cfg) {
                fail(&e);
            }
            let _ = server::request_unix(&json!({
                "op": "act",
                "action": "board.save_machine",
                "args": {"machine": cfg},
            }));
            println!("created {} ({})", path.display(), cfg.machine_id);
        }
        Some("set-state-repo") => {
            let url = parse_set_state_repo_arg(&args[1..]).unwrap_or_else(|e| fail(&e));
            match machine::set_state_repo(&paths::machine_json(), url) {
                Ok(cfg) => {
                    let _ = server::request_unix(&json!({
                        "op": "act",
                        "action": "board.save_machine",
                        "args": {"machine": &cfg},
                    }));
                    print_pretty(&cfg);
                }
                Err(e) => fail(&e),
            }
        }
        Some("set-max-swarms") => {
            let n = parse_set_max_swarms_arg(&args[1..]).unwrap_or_else(|e| fail(&e));
            match machine::set_max_swarms(&paths::machine_json(), n) {
                Ok(cfg) => {
                    let _ = server::request_unix(&json!({
                        "op": "act",
                        "action": "board.save_machine",
                        "args": {"machine": &cfg},
                    }));
                    print_pretty(&cfg);
                }
                Err(e) => fail(&e),
            }
        }
        _ => fail(USAGE),
    }
}

fn cmd_routines(args: &[String]) {
    match args.first().map(String::as_str) {
        Some("list") | None => {
            let state = server::request_unix(&json!({"op": "state"}))
                .map(|v| v["value"].clone())
                .unwrap_or_else(|_| {
                    runner::Runner::new(
                        paths::routines_dir(),
                        paths::runs_dir(),
                        paths::worktrees_dir(),
                    )
                    .view_json()
                });
            print_pretty(&state);
        }
        Some("run") => {
            let Some(slug) = args.get(1) else {
                fail("usage: flightdeck routines run <slug>")
            };
            let _ = server::hub_start();
            match server::request_unix(
                &json!({"op": "act", "action": "run", "args": {"slug": slug}}),
            ) {
                Ok(v) if v["ok"] == true => println!("{v}"),
                Ok(v) => fail(v["error"].as_str().unwrap_or("failed")),
                Err(e) => fail(&e),
            }
        }
        Some("stop") => {
            let (Some(slug), Some(run_id)) = (args.get(1), args.get(2)) else {
                fail("usage: flightdeck routines stop <slug> <run-id>");
            };
            match server::request_unix(
                &json!({"op": "act", "action": "stop", "args": {"slug": slug, "run_id": run_id}}),
            ) {
                Ok(v) if v["ok"] == true => println!("{v}"),
                Ok(v) => fail(v["error"].as_str().unwrap_or("failed")),
                Err(e) => fail(&e),
            }
        }
        Some("answer") => {
            let (Some(slug), Some(run_id), Some(choice)) = (args.get(1), args.get(2), args.get(3))
            else {
                fail("usage: flightdeck routines answer <slug> <run-id> <choice> [note]");
            };
            let note = args.get(4).cloned();
            let _ = server::hub_start();
            match server::request_unix(
                &json!({"op": "act", "action": "answer", "args": {"slug": slug, "run_id": run_id, "choice": choice, "note": note}}),
            ) {
                Ok(v) if v["ok"] == true => println!("{v}"),
                Ok(v) => fail(v["error"].as_str().unwrap_or("failed")),
                Err(e) => fail(&e),
            }
        }
        Some("init") => {
            let kind = args.get(1).map(String::as_str).unwrap_or("t3-approval");
            let slug = paths::safe_slug(args.get(2).map(String::as_str).unwrap_or(match kind {
                "shell" => "health-check",
                "daily" => "daily-summary",
                _ => "audit-and-upgrade",
            }));
            let cwd = args.get(3).map(String::as_str).unwrap_or("~");
            let title = slug.replace('-', " ");
            let content = routine::template_content(kind, &title, cwd);
            let dir = paths::routines_dir();
            if let Err(e) = std::fs::create_dir_all(&dir) {
                fail(&e.to_string());
            }
            let path = dir.join(format!("{slug}.md"));
            if path.exists() {
                fail(&format!("{} already exists", path.display()));
            }
            if let Err(e) = paths::write_atomic(&path, content.as_bytes()) {
                fail(&e.to_string());
            }
            println!("created {}", path.display());
        }
        _ => fail(USAGE),
    }
}

fn cmd_notify(args: &[String]) {
    let flag = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
    };
    let title = flag("--title").unwrap_or("Flightdeck");
    let body = flag("--body").unwrap_or("");
    let subtitle = flag("--subtitle");
    if let Err(e) = notify::post(title, body, subtitle) {
        fail(&e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn actor_flag_resolution_enforces_hc_terminal_without_human_override() {
        let (actor, pos) = extract_actor_flags(&vec_s(&["ws", "C-1"]), false).unwrap();
        assert_eq!(actor, board::Actor::Human);
        assert_eq!(pos, vec_s(&["ws", "C-1"]));

        let (actor, pos) = extract_actor_flags(&vec_s(&["ws", "C-1"]), true).unwrap();
        assert_eq!(actor, board::Actor::Agent);
        assert_eq!(pos, vec_s(&["ws", "C-1"]));

        assert!(extract_actor_flags(&vec_s(&["ws", "C-1", "--human"]), true).is_err());
        assert!(extract_actor_flags(&vec_s(&["ws", "C-1", "--actor", "human"]), true).is_err());
        assert!(extract_actor_flags(&vec_s(&["ws", "C-1", "--actor=human"]), true).is_err());

        let (actor, pos) = extract_actor_flags(&vec_s(&["ws", "C-1", "--agent"]), true).unwrap();
        assert_eq!(actor, board::Actor::Agent);
        assert_eq!(pos, vec_s(&["ws", "C-1"]));

        let (actor, _) =
            extract_actor_flags(&vec_s(&["--actor=agent", "ws", "C-1"]), false).unwrap();
        assert_eq!(actor, board::Actor::Agent);

        let (actor, _) = extract_actor_flags(&vec_s(&["ws", "C-1", "--human"]), false).unwrap();
        assert_eq!(actor, board::Actor::Human);

        assert!(extract_actor_flags(&vec_s(&["--human", "--agent"]), false).is_err());
        assert!(extract_actor_flags(&vec_s(&["--actor", "robot"]), false).is_err());
    }

    #[test]
    fn dry_run_run_hook_and_json_file_loader_work() {
        let (dry, pos) = extract_dry_run_flag(&vec_s(&["ws", "--dry-run", "{}"]));
        assert!(dry);
        assert_eq!(pos, vec_s(&["ws", "{}"]));

        let (run_hook, pos) = extract_run_hook_flag(&vec_s(&["ws", "C-1", "--run-hook", "D-1=0"]));
        assert!(run_hook);
        assert_eq!(pos, vec_s(&["ws", "C-1", "D-1=0"]));

        let parsed = load_json_arg(r#"{"name":"Acme"}"#).unwrap();
        assert_eq!(parsed["name"], "Acme");

        let path =
            std::env::temp_dir().join(format!("flightdeck-cli-json-{}.json", std::process::id()));
        std::fs::write(&path, r#"{"max_attempts":5}"#).unwrap();
        let from_file = load_json_arg(&format!("@{}", path.display())).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(from_file["max_attempts"], 5);
    }

    #[test]
    fn equals_flag_parsers_and_set_state_repo_work() {
        let reval = parse_revalidate_flags(&vec_s(&[
            "shopms",
            "BL-1",
            "--sha=deadbeef",
            "--summary=All green",
            r#"--evidence=[{"text":"ok","ok":true}]"#,
        ]))
        .unwrap();
        assert_eq!(reval.pos, vec_s(&["shopms", "BL-1"]));
        assert_eq!(reval.sha.as_deref(), Some("deadbeef"));
        assert_eq!(reval.summary.as_deref(), Some("All green"));
        assert!(reval.evidence_raw.as_deref().unwrap().starts_with('['));

        let run = parse_run_flags(&vec_s(&[
            "shopms",
            "BL-1",
            "--tool=codex",
            "--machine=nhons-macbook-pro",
        ]))
        .unwrap();
        assert_eq!(run.pos, vec_s(&["shopms", "BL-1"]));
        assert_eq!(run.tool, "codex");
        assert_eq!(run.machine.as_deref(), Some("nhons-macbook-pro"));

        let link =
            parse_link_terminal_flags(&vec_s(&["shopms", "BL-1", "local:t9", "--track=mobile"]))
                .unwrap();
        assert_eq!(link.pos, vec_s(&["shopms", "BL-1", "local:t9"]));
        assert_eq!(link.track_label.as_deref(), Some("mobile"));

        let report = parse_report_flags(&vec_s(&[
            "shopms",
            "BL-1",
            "--verdict=pass",
            "--sha=abc1234",
            "--summary=Checks ok",
            "--changed=Updated API",
            "--verified=cargo test",
            "--risk=Low",
        ]))
        .unwrap();
        assert_eq!(report.pos, vec_s(&["shopms", "BL-1"]));
        assert_eq!(report.verdict.as_deref(), Some("pass"));
        assert_eq!(report.sha.as_deref(), Some("abc1234"));
        assert_eq!(report.summary.as_deref(), Some("Checks ok"));
        assert_eq!(report.summary_changed.as_deref(), Some("Updated API"));
        assert_eq!(report.summary_verified.as_deref(), Some("cargo test"));
        assert_eq!(report.summary_risk.as_deref(), Some("Low"));

        let (prof, pos) = extract_profile_flag(&vec_s(&["repo", "key", "--profile=state"]));
        assert_eq!(prof.as_deref(), Some("state"));
        assert_eq!(pos, vec_s(&["repo", "key"]));

        assert_eq!(
            parse_set_state_repo_arg(&vec_s(&["git@github.com:acme/state.git"])).unwrap(),
            Some("git@github.com:acme/state.git".into())
        );
        assert_eq!(
            parse_set_state_repo_arg(&vec_s(&["--clear"])).unwrap(),
            None
        );
        assert!(parse_set_state_repo_arg(&vec_s(&[])).is_err());
        assert!(parse_set_state_repo_arg(&vec_s(&["--unknown"])).is_err());

        assert_eq!(parse_set_max_swarms_arg(&vec_s(&["4"])).unwrap(), 4);
        assert!(parse_set_max_swarms_arg(&vec_s(&[])).is_err());
        assert!(parse_set_max_swarms_arg(&vec_s(&["abc"])).is_err());

        let mode_eq = parse_mode_flags(&vec_s(&[
            "shopms",
            "coordinator",
            "--coordinator=nhons-macbook-pro/t112",
        ]))
        .unwrap();
        assert_eq!(mode_eq.pos, vec_s(&["shopms", "coordinator"]));
        assert_eq!(
            mode_eq.coordinator.as_deref(),
            Some("nhons-macbook-pro/t112")
        );
        assert!(!mode_eq.clear_coordinator);

        let mode_clear =
            parse_mode_flags(&vec_s(&["shopms", "observer", "--clear-coordinator"])).unwrap();
        assert!(mode_clear.clear_coordinator);
        assert!(mode_clear.coordinator.is_none());
        assert!(
            parse_mode_flags(&vec_s(&[
                "shopms",
                "coordinator",
                "--coordinator",
                "t1",
                "--clear-coordinator"
            ]))
            .is_err()
        );

        let ask_env =
            parse_ask_flags(&vec_s(&["shopms", "T-1", "Need schema?"]), Some("t77")).unwrap();
        assert_eq!(ask_env.from_terminal.as_deref(), Some("t77"));
        assert_eq!(ask_env.pos, vec_s(&["shopms", "T-1", "Need schema?"]));

        let ask_flag = parse_ask_flags(
            &vec_s(&[
                "shopms",
                "T-1",
                "Need schema?",
                "--from=nhons-macbook-pro/t88",
            ]),
            Some("t77"),
        )
        .unwrap();
        assert_eq!(
            ask_flag.from_terminal.as_deref(),
            Some("nhons-macbook-pro/t88")
        );

        let reply_esc = parse_reply_flags(&vec_s(&["shopms", "T-1", "ask-2", "--escalate"]));
        assert!(reply_esc.escalate_po);
        assert_eq!(reply_esc.pos, vec_s(&["shopms", "T-1", "ask-2"]));

        let spawn_c = parse_spawn_coordinator_flags(&vec_s(&[
            "shopms",
            "--tool=claude",
            "--machine=nhons-macbook-pro",
        ]))
        .unwrap();
        assert_eq!(spawn_c.pos, vec_s(&["shopms"]));
        assert_eq!(spawn_c.tool.as_deref(), Some("claude"));
        assert_eq!(spawn_c.machine.as_deref(), Some("nhons-macbook-pro"));
    }

    #[test]
    fn skill_doc_stays_concise_and_covers_guardrails() {
        let lines = skill::SKILL_MD.lines().count();
        assert!(
            (50..=94).contains(&lines),
            "unexpected skill line count: {lines}"
        );
        for token in [
            "HC_TERMINAL_ID",
            "board detect",
            "board schema",
            "board context",
            "board export",
            "board sync-state",
            "board delete",
            "board mode",
            "board ask",
            "board reply",
            "board followup",
            "board inbox",
            "board spawn-coordinator",
            "machine set-state-repo",
            "machine set-max-swarms",
            "sync_enabled",
            "board batch",
            "board report",
            "board autopilot",
            "board sync-gh",
            "board register-remote",
            "gate_hook",
            "gh_repo",
            "max_attempts",
            "--changed",
            "--verified",
            "--risk",
        ] {
            assert!(
                skill::SKILL_MD.contains(token),
                "SKILL_MD missing required token {token:?}"
            );
        }
    }
}
