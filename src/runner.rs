//! Durable multi-step routine runner: evaluates schedules, runs prechecks, isolates worktrees,
//! executes agent/shell steps with per-step handoff, pauses durably at `ask` approval gates,
//! and pushes every state change to subscribed UI clients.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::paths;
use crate::routine::{self, NotifyPolicy, Routine, StepDef, StepKind, WorktreeMode};
use crate::schedule::{self, Due};

const TICK: Duration = Duration::from_secs(5);
const PRECHECK_TIMEOUT: Duration = Duration::from_secs(60);
const SLEEP_JUMP_MS: u64 = 30_000;
const SLEEP_SETTLE_MS: u64 = 120_000;
const KEEP_RUNS: usize = 50;
const MAX_CONCURRENT: usize = 3;
const WEEK_MS: u64 = 7 * 86_400_000;

/// Pending human approval prompt surfaced in Orca Bell and the Routines tab.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingAsk {
    pub step_index: usize,
    pub step_name: String,
    pub title: String,
    pub choices: Vec<String>,
    pub summary: String,
    pub asked_at: u64,
    pub expires_at: u64,
}

/// Durable checkpoint recorded for each step in a routine run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepCheckpoint {
    pub index: usize,
    pub name: String,
    pub kind: String,
    pub agent: String,
    pub model: String,
    pub status: String,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub summary: String,
    pub output_path: Option<String>,
    pub choice: Option<String>,
    pub note: Option<String>,
}

/// Persistent record of a single routine run stored on disk.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: String,
    pub slug: String,
    pub routine_name: String,
    pub status: String,
    pub outcome_note: String,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub scheduled_at: Option<u64>,
    pub unread: bool,
    pub worktree_path: Option<String>,
    pub worktree_branch: Option<String>,
    pub current_step: usize,
    pub steps: Vec<StepCheckpoint>,
    pub pending_ask: Option<PendingAsk>,
    pub cost_usd: f64,
    pub pid: Option<u32>,
}

#[derive(Default)]
struct State {
    runs: HashMap<String, Vec<RunRecord>>,
    last_checked: HashMap<String, u64>,
    active_pids: HashMap<(String, String), u32>,
    cancelled: HashSet<(String, String)>,
    routines_sig: Vec<(String, u64, u128)>,
    settle_until_ms: u64,
}

/// Shared routine scheduler and state store.
pub struct Runner {
    routines_dir: PathBuf,
    runs_dir: PathBuf,
    worktrees_dir: PathBuf,
    state: Mutex<State>,
    version: AtomicU64,
    notify_lock: Mutex<u64>,
    notify_cv: Condvar,
}

impl Runner {
    /// Creates a runner backed by the configured Flightdeck directories and recovers durable state.
    pub fn new(routines_dir: PathBuf, runs_dir: PathBuf, worktrees_dir: PathBuf) -> Arc<Self> {
        let initial_sig = routines_fingerprint(&routines_dir);
        let runner = Arc::new(Self {
            routines_dir,
            runs_dir,
            worktrees_dir,
            state: Mutex::new(State {
                routines_sig: initial_sig,
                ..State::default()
            }),
            version: AtomicU64::new(1),
            notify_lock: Mutex::new(1),
            notify_cv: Condvar::new(),
        });
        runner.recover_from_disk();
        runner
    }

    /// Loads persisted runs from disk; keeps `waiting_approval` runs alive and marks dead `running` runs interrupted.
    fn recover_from_disk(&self) {
        let now = paths::now_ms();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(entries) = std::fs::read_dir(&self.runs_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path().join("runs.json");
            let Some(slug) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(mut list) = serde_json::from_str::<Vec<RunRecord>>(&text) else {
                continue;
            };
            let mut dirty = false;
            for run in &mut list {
                if run.status == "running" {
                    let alive = run.pid.is_some_and(pid_alive);
                    if !alive {
                        run.status = "failed".into();
                        run.outcome_note = "Interrupted when Flightdeck hub restarted.".into();
                        run.finished_at = Some(now);
                        run.pid = None;
                        run.unread = true;
                        for step in &mut run.steps {
                            if step.status == "running" {
                                step.status = "failed".into();
                                step.finished_at = Some(now);
                            }
                        }
                        dirty = true;
                    }
                }
            }
            if let Some(latest) = list.first() {
                let ts = latest.scheduled_at.unwrap_or(latest.started_at);
                st.last_checked.insert(slug.clone(), ts);
            }
            if dirty {
                let _ = save_runs_file(&self.runs_dir, &slug, &list);
            }
            st.runs.insert(slug, list);
        }
    }

    /// Returns the current monotonic state version for subscriber push detection.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::SeqCst)
    }

    /// Waits until state version advances past `since` or `timeout` elapses.
    pub fn wait_change(&self, since: u64, timeout: Duration) -> u64 {
        let guard = self.notify_lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard > since {
            return *guard;
        }
        let (guard, _) = self
            .notify_cv
            .wait_timeout_while(guard, timeout, |v| *v <= since)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }

    fn bump(&self) {
        let next = self.version.fetch_add(1, Ordering::SeqCst) + 1;
        let mut guard = self.notify_lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = next;
        self.notify_cv.notify_all();
    }

    /// Starts the background 5-second scheduler loop on its own thread.
    pub fn start_scheduler(self: &Arc<Self>) {
        let runner = Arc::clone(self);
        std::thread::spawn(move || {
            let mut last_wall = paths::now_ms();
            let mut last_mono = Instant::now();
            loop {
                std::thread::sleep(TICK);
                let now_wall = paths::now_ms();
                let elapsed_mono = last_mono.elapsed().as_millis() as u64;
                let elapsed_wall = now_wall.saturating_sub(last_wall);
                if elapsed_wall > elapsed_mono.saturating_add(SLEEP_JUMP_MS) {
                    let mut st = runner.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.settle_until_ms = now_wall.saturating_add(SLEEP_SETTLE_MS);
                }
                last_wall = now_wall;
                last_mono = Instant::now();
                runner.tick(now_wall);
            }
        });
    }

    /// Runs one scheduler tick: detects file hot-reloads, expires timed-out `ask` gates, and launches due routines.
    pub fn tick(self: &Arc<Self>, now_ms: u64) {
        self.expire_asks(now_ms);
        let sig = routines_fingerprint(&self.routines_dir);
        let routines = routine::load_all(&self.routines_dir);
        let mut to_launch: Vec<(Routine, u64)> = Vec::new();
        let mut changed = false;

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if sig != st.routines_sig {
                st.routines_sig = sig;
                changed = true;
            }
            if now_ms < st.settle_until_ms {
                if changed {
                    drop(st);
                    self.bump();
                }
                return;
            }
            let running_total: usize = st
                .runs
                .values()
                .flatten()
                .filter(|r| r.status == "running")
                .count();
            let mut slots = MAX_CONCURRENT.saturating_sub(running_total);

            for r in routines {
                if r.paused {
                    continue;
                }
                let Ok(when) = &r.when else {
                    continue;
                };
                let Ok(zone) = &r.zone else {
                    continue;
                };
                let already_busy = st.runs.get(&r.slug).is_some_and(|list| {
                    list.iter()
                        .any(|run| matches!(run.status.as_str(), "running" | "waiting_approval"))
                });
                if already_busy {
                    continue;
                }
                let last = *st.last_checked.entry(r.slug.clone()).or_insert(now_ms);
                match schedule::check_due(when, zone, last, now_ms, r.catch_up_mins) {
                    Due::Waiting => {}
                    Due::Missed(scheduled) => {
                        st.last_checked.insert(r.slug.clone(), scheduled);
                        let run = RunRecord {
                            id: format!("run-{now_ms}"),
                            slug: r.slug.clone(),
                            routine_name: r.name.clone(),
                            status: "missed".into(),
                            outcome_note:
                                "Missed scheduled window while machine slept or hub was off.".into(),
                            started_at: now_ms,
                            finished_at: Some(now_ms),
                            scheduled_at: Some(scheduled),
                            unread: r.notify == NotifyPolicy::Always,
                            worktree_path: None,
                            worktree_branch: None,
                            current_step: 0,
                            steps: Vec::new(),
                            pending_ask: None,
                            cost_usd: 0.0,
                            pid: None,
                        };
                        push_run(&self.runs_dir, &mut st, run);
                        changed = true;
                    }
                    Due::Now(scheduled) => {
                        if slots == 0 {
                            continue;
                        }
                        slots -= 1;
                        st.last_checked.insert(r.slug.clone(), scheduled);
                        to_launch.push((r, scheduled));
                    }
                }
            }
        }

        if changed {
            self.bump();
        }
        for (r, scheduled) in to_launch {
            let _ = self.launch_routine(r, Some(scheduled));
        }
    }

    fn expire_asks(&self, now_ms: u64) {
        let mut changed = false;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let slugs: Vec<String> = st.runs.keys().cloned().collect();
        for slug in slugs {
            let Some(list) = st.runs.get_mut(&slug) else {
                continue;
            };
            let mut dirty = false;
            for run in list.iter_mut() {
                if run.status == "waiting_approval"
                    && let Some(ask) = &run.pending_ask
                    && ask.expires_at > 0
                    && now_ms >= ask.expires_at
                {
                    let idx = ask.step_index;
                    if let Some(step) = run.steps.get_mut(idx) {
                        step.status = "stopped".into();
                        step.finished_at = Some(now_ms);
                        step.summary = "Approval timed out".into();
                    }
                    run.pending_ask = None;
                    run.status = "stopped".into();
                    run.outcome_note = "Approval gate timed out.".into();
                    run.finished_at = Some(now_ms);
                    run.unread = true;
                    dirty = true;
                    changed = true;
                }
            }
            if dirty {
                let _ = save_runs_file(&self.runs_dir, &slug, list);
            }
        }
        if changed {
            drop(st);
            self.bump();
        }
    }

    /// Returns whether any scheduled, active, or awaiting-approval routine requires keeping the hub alive.
    pub fn has_background_work(&self) -> bool {
        let routines = routine::load_all(&self.routines_dir);
        if routines
            .iter()
            .any(|r| !r.paused && !matches!(r.when, Ok(schedule::When::Manual)))
        {
            return true;
        }
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.runs
            .values()
            .flatten()
            .any(|run| matches!(run.status.as_str(), "running" | "waiting_approval"))
    }

    /// Triggers a routine run immediately by slug.
    pub fn run_now(self: &Arc<Self>, slug: &str) -> Result<String, String> {
        let routines = routine::load_all(&self.routines_dir);
        let r = routines
            .into_iter()
            .find(|r| r.slug == slug)
            .ok_or_else(|| format!("routine {slug:?} not found"))?;
        self.launch_routine(r, None)
    }

    fn launch_routine(
        self: &Arc<Self>,
        r: Routine,
        scheduled_at: Option<u64>,
    ) -> Result<String, String> {
        let now = paths::now_ms();
        let run_id = format!("r-{now}");
        let checkpoints: Vec<StepCheckpoint> = r
            .steps
            .iter()
            .enumerate()
            .map(|(i, s)| match s {
                StepDef::Exec {
                    name,
                    engine,
                    agent,
                    model,
                    ..
                } => StepCheckpoint {
                    index: i,
                    name: name.clone(),
                    kind: if *engine == StepKind::Shell {
                        "shell".into()
                    } else {
                        "agent".into()
                    },
                    agent: agent.clone(),
                    model: model.clone(),
                    status: "pending".into(),
                    started_at: None,
                    finished_at: None,
                    summary: String::new(),
                    output_path: None,
                    choice: None,
                    note: None,
                },
                StepDef::Ask { name, title, .. } => StepCheckpoint {
                    index: i,
                    name: name.clone(),
                    kind: "ask".into(),
                    agent: String::new(),
                    model: String::new(),
                    status: "pending".into(),
                    started_at: None,
                    finished_at: None,
                    summary: title.clone(),
                    output_path: None,
                    choice: None,
                    note: None,
                },
            })
            .collect();

        // Enforce weekly budget before starting.
        if let Some(budget) = r.budget_usd {
            let spent = self.weekly_spend(&r.slug, now);
            if spent >= budget {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let rec = RunRecord {
                    id: run_id.clone(),
                    slug: r.slug.clone(),
                    routine_name: r.name.clone(),
                    status: "skipped".into(),
                    outcome_note: format!("Weekly budget reached (${spent:.2} / ${budget:.2})."),
                    started_at: now,
                    finished_at: Some(now),
                    scheduled_at,
                    unread: r.notify != NotifyPolicy::Never,
                    worktree_path: None,
                    worktree_branch: None,
                    current_step: 0,
                    steps: checkpoints,
                    pending_ask: None,
                    cost_usd: 0.0,
                    pid: None,
                };
                push_run(&self.runs_dir, &mut st, rec);
                drop(st);
                self.bump();
                return Ok(run_id);
            }
        }

        let record = RunRecord {
            id: run_id.clone(),
            slug: r.slug.clone(),
            routine_name: r.name.clone(),
            status: "running".into(),
            outcome_note: String::new(),
            started_at: now,
            finished_at: None,
            scheduled_at,
            unread: false,
            worktree_path: None,
            worktree_branch: None,
            current_step: 0,
            steps: checkpoints,
            pending_ask: None,
            cost_usd: 0.0,
            pid: None,
        };

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.cancelled.remove(&(r.slug.clone(), run_id.clone()));
            push_run(&self.runs_dir, &mut st, record);
        }
        self.bump();

        let runner = Arc::clone(self);
        let id_clone = run_id.clone();
        std::thread::spawn(move || {
            runner.execute_from_step(r, id_clone, 0, None, None);
        });
        Ok(run_id)
    }

    fn weekly_spend(&self, slug: &str, now_ms: u64) -> f64 {
        let cutoff = now_ms.saturating_sub(WEEK_MS);
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.runs
            .get(slug)
            .into_iter()
            .flatten()
            .filter(|r| r.started_at >= cutoff)
            .map(|r| r.cost_usd)
            .sum()
    }

    /// Executes steps starting from `start_step`, supporting durable resumption after `ask` approval.
    fn execute_from_step(
        self: &Arc<Self>,
        r: Routine,
        run_id: String,
        start_step: usize,
        prev_summary: Option<String>,
        approval_note: Option<String>,
    ) {
        let base_cwd = PathBuf::from(&r.cwd);
        if !base_cwd.is_dir() {
            self.finish_run(
                &r.slug,
                &run_id,
                "failed",
                format!("Folder does not exist: {}", r.cwd),
                r.notify,
            );
            return;
        }

        // Precheck runs only before step 0.
        if start_step == 0 && !r.precheck.trim().is_empty() {
            match run_process_capture(
                "sh",
                &["-c", &r.precheck],
                &base_cwd,
                PRECHECK_TIMEOUT,
                |_| {},
            ) {
                Ok((0, _)) => {}
                Ok((code, _)) => {
                    self.finish_run(
                        &r.slug,
                        &run_id,
                        "skipped",
                        format!("Precheck exited with code {code}: nothing to do."),
                        NotifyPolicy::Never,
                    );
                    return;
                }
                Err(err) => {
                    self.finish_run(
                        &r.slug,
                        &run_id,
                        "failed",
                        format!("Precheck failed: {err}"),
                        r.notify,
                    );
                    return;
                }
            }
        }

        // Reuse existing worktree if resuming after approval, or isolate automatically in Git repos.
        let mut exec_cwd = base_cwd.clone();
        if let Some(existing_wt) = self.get_worktree(&r.slug, &run_id) {
            exec_cwd = PathBuf::from(existing_wt);
        } else if start_step == 0 {
            let should_create = match r.worktree {
                WorktreeMode::Off => false,
                WorktreeMode::Always => true,
                WorktreeMode::Auto => has_git_head(&base_cwd),
            };
            if should_create {
                match create_worktree(&base_cwd, &self.worktrees_dir, &r.slug, &run_id) {
                    Ok((wt_path, branch)) => {
                        exec_cwd = wt_path.clone();
                        self.mutate_run(&r.slug, &run_id, |run| {
                            run.worktree_path = Some(wt_path.to_string_lossy().into_owned());
                            run.worktree_branch = Some(branch);
                        });
                    }
                    Err(err) => {
                        if r.worktree == WorktreeMode::Always {
                            self.finish_run(
                                &r.slug,
                                &run_id,
                                "failed",
                                format!("Could not create git worktree: {err}"),
                                r.notify,
                            );
                            return;
                        }
                    }
                }
            }
        }

        let mut carry_context = prev_summary.unwrap_or_default();
        if let Some(note) = approval_note
            && !note.trim().is_empty()
        {
            carry_context.push_str(&format!("\n\nOperator approval: {note}"));
        }

        for idx in start_step..r.steps.len() {
            if self.is_cancelled(&r.slug, &run_id) {
                self.finish_run(
                    &r.slug,
                    &run_id,
                    "stopped",
                    "Stopped by user.",
                    NotifyPolicy::Never,
                );
                return;
            }

            match &r.steps[idx] {
                StepDef::Ask {
                    name,
                    title,
                    choices,
                    timeout_mins,
                } => {
                    let now = paths::now_ms();
                    let expires_at = now.saturating_add(timeout_mins.saturating_mul(60_000));
                    let summary = first_lines(&carry_context, 4);
                    self.mutate_run(&r.slug, &run_id, |run| {
                        run.current_step = idx;
                        run.status = "waiting_approval".into();
                        run.outcome_note = format!("Waiting for approval: {title}");
                        run.unread = true;
                        run.pid = None;
                        run.pending_ask = Some(PendingAsk {
                            step_index: idx,
                            step_name: name.clone(),
                            title: title.clone(),
                            choices: choices.clone(),
                            summary: summary.clone(),
                            asked_at: now,
                            expires_at,
                        });
                        if let Some(cp) = run.steps.get_mut(idx) {
                            cp.status = "waiting".into();
                            cp.started_at = Some(now);
                            cp.summary = title.clone();
                        }
                    });
                    return;
                }
                StepDef::Exec {
                    name,
                    engine,
                    agent,
                    model,
                    tools,
                    stop_if_empty,
                    prompt,
                } => {
                    let step_start = paths::now_ms();
                    self.mutate_run(&r.slug, &run_id, |run| {
                        run.current_step = idx;
                        run.status = "running".into();
                        if let Some(cp) = run.steps.get_mut(idx) {
                            cp.status = "running".into();
                            cp.started_at = Some(step_start);
                        }
                    });

                    let full_prompt = if carry_context.trim().is_empty()
                        || *engine == StepKind::Shell
                    {
                        prompt.clone()
                    } else {
                        format!(
                            "Context from previous step:\n---\n{}\n---\n\nCurrent step ({name}):\n{prompt}",
                            truncate_chars(&carry_context, 8000)
                        )
                    };

                    let timeout = Duration::from_secs(r.timeout_mins.max(1).saturating_mul(60));
                    let slug_ref = r.slug.clone();
                    let id_ref = run_id.clone();
                    let runner_pid = Arc::clone(self);
                    let on_pid = move |pid: u32| {
                        let mut st = runner_pid.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.active_pids
                            .insert((slug_ref.clone(), id_ref.clone()), pid);
                        if let Some(run) = st
                            .runs
                            .get_mut(&slug_ref)
                            .and_then(|l| l.iter_mut().find(|x| x.id == id_ref))
                        {
                            run.pid = Some(pid);
                        }
                    };

                    let spec = ExecSpec {
                        engine: *engine,
                        agent,
                        model,
                        tools,
                        prompt: &full_prompt,
                        cwd: &exec_cwd,
                        timeout,
                    };
                    let res = execute_step(&spec, on_pid);
                    {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.active_pids.remove(&(r.slug.clone(), run_id.clone()));
                    }

                    if self.is_cancelled(&r.slug, &run_id) {
                        self.finish_run(
                            &r.slug,
                            &run_id,
                            "stopped",
                            "Stopped by user.",
                            NotifyPolicy::Never,
                        );
                        return;
                    }

                    let step_end = paths::now_ms();
                    match res {
                        Ok(out) => {
                            let out_file = self
                                .runs_dir
                                .join(&r.slug)
                                .join(format!("{run_id}-{idx}-{}.md", paths::safe_slug(name)));
                            let _ = paths::write_atomic(&out_file, out.text.as_bytes());
                            let summary = first_lines(&out.text, 2);
                            self.mutate_run(&r.slug, &run_id, |run| {
                                run.cost_usd += out.cost_usd;
                                run.pid = None;
                                if let Some(cp) = run.steps.get_mut(idx) {
                                    cp.status = "ok".into();
                                    cp.finished_at = Some(step_end);
                                    cp.summary = summary.clone();
                                    cp.output_path = Some(out_file.to_string_lossy().into_owned());
                                }
                            });

                            if *stop_if_empty && is_nothing_to_do(&out.text) {
                                for rem in (idx + 1)..r.steps.len() {
                                    self.mutate_run(&r.slug, &run_id, |run| {
                                        if let Some(cp) = run.steps.get_mut(rem) {
                                            cp.status = "skipped".into();
                                        }
                                    });
                                }
                                self.finish_run(
                                    &r.slug,
                                    &run_id,
                                    "stopped",
                                    "Nothing to do — stopped early.",
                                    NotifyPolicy::Never,
                                );
                                return;
                            }
                            carry_context = out.text;
                        }
                        Err(err) => {
                            let out_file = self
                                .runs_dir
                                .join(&r.slug)
                                .join(format!("{run_id}-{idx}-{}.md", paths::safe_slug(name)));
                            let _ = paths::write_atomic(&out_file, err.as_bytes());
                            self.mutate_run(&r.slug, &run_id, |run| {
                                run.pid = None;
                                if let Some(cp) = run.steps.get_mut(idx) {
                                    cp.status = "failed".into();
                                    cp.finished_at = Some(step_end);
                                    cp.summary = first_lines(&err, 2);
                                    cp.output_path = Some(out_file.to_string_lossy().into_owned());
                                }
                            });
                            self.finish_run(
                                &r.slug,
                                &run_id,
                                "failed",
                                first_lines(&err, 1),
                                r.notify,
                            );
                            return;
                        }
                    }
                }
            }
        }

        let summary = first_lines(&carry_context, 1);
        let note = if summary.is_empty() {
            "Completed.".into()
        } else {
            summary
        };
        self.finish_run(&r.slug, &run_id, "ok", note, r.notify);
    }

    /// Answers a pending `ask` approval gate, resuming into the next step or stopping if skipped.
    pub fn answer_ask(
        self: &Arc<Self>,
        slug: &str,
        run_id: &str,
        choice: &str,
        note: Option<&str>,
    ) -> Result<String, String> {
        let now = paths::now_ms();
        let routines = routine::load_all(&self.routines_dir);
        let r = routines
            .into_iter()
            .find(|x| x.slug == slug)
            .ok_or_else(|| format!("routine {slug:?} not found"))?;

        let (next_step, prev_output, reject) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let list = st
                .runs
                .get_mut(slug)
                .ok_or_else(|| format!("no runs for {slug:?}"))?;
            let run = list
                .iter_mut()
                .find(|x| x.id == run_id)
                .ok_or_else(|| format!("run {run_id:?} not found"))?;
            let ask = run
                .pending_ask
                .take()
                .ok_or("this run is not waiting on an approval gate")?;
            let idx = ask.step_index;
            let reject = is_rejection(choice);

            // Load previous step output to pass forward to the next step.
            let prev_output = (0..idx)
                .rev()
                .find_map(|i| run.steps.get(i).and_then(|s| s.output_path.as_ref()))
                .and_then(|p| std::fs::read_to_string(p).ok())
                .unwrap_or_else(|| ask.summary.clone());

            if let Some(cp) = run.steps.get_mut(idx) {
                cp.status = if reject {
                    "stopped".into()
                } else {
                    "ok".into()
                };
                cp.finished_at = Some(now);
                cp.choice = Some(choice.to_string());
                cp.note = note.map(str::to_string);
                cp.summary = format!("{}: {choice}", ask.title);
            }

            if reject {
                for rem in (idx + 1)..run.steps.len() {
                    if let Some(cp) = run.steps.get_mut(rem) {
                        cp.status = "skipped".into();
                    }
                }
                run.status = "stopped".into();
                run.outcome_note = format!("Stopped after choosing {choice:?}.");
                run.finished_at = Some(now);
                run.unread = false;
            } else {
                run.status = "running".into();
                run.current_step = idx + 1;
                run.outcome_note = format!("Approved ({choice}) — continuing…");
                run.unread = false;
            }
            let _ = save_runs_file(&self.runs_dir, slug, list);
            (idx + 1, prev_output, reject)
        };

        self.bump();
        if reject {
            return Ok(format!("Stopped ({choice})"));
        }

        let runner = Arc::clone(self);
        let id_owned = run_id.to_string();
        let approval = match note.filter(|n| !n.trim().is_empty()) {
            Some(n) => format!("Choice: {choice}\nNote: {n}"),
            None => format!("Choice: {choice}"),
        };
        std::thread::spawn(move || {
            runner.execute_from_step(r, id_owned, next_step, Some(prev_output), Some(approval));
        });
        Ok(format!("Approved ({choice}) — running next step"))
    }

    /// Stops a running or waiting routine run and terminates its process group.
    pub fn stop_run(&self, slug: &str, run_id: &str) -> Result<String, String> {
        let now = paths::now_ms();
        let pid = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.cancelled.insert((slug.to_string(), run_id.to_string()));
            let pid = st
                .active_pids
                .remove(&(slug.to_string(), run_id.to_string()));
            if let Some(list) = st.runs.get_mut(slug)
                && let Some(run) = list.iter_mut().find(|r| r.id == run_id)
                && matches!(run.status.as_str(), "running" | "waiting_approval")
            {
                run.status = "stopped".into();
                run.outcome_note = "Stopped by user.".into();
                run.finished_at = Some(now);
                run.pending_ask = None;
                run.pid = None;
                for step in &mut run.steps {
                    if matches!(step.status.as_str(), "running" | "waiting") {
                        step.status = "stopped".into();
                        step.finished_at = Some(now);
                    }
                }
                let _ = save_runs_file(&self.runs_dir, slug, list);
            }
            pid
        };
        if let Some(pid) = pid {
            kill_group(pid);
        }
        self.bump();
        Ok("Stopped".into())
    }

    /// Toggles `paused` on a routine Markdown file on disk.
    pub fn toggle_pause(&self, slug: &str, paused: Option<bool>) -> Result<bool, String> {
        let path = self.routines_dir.join(format!("{slug}.md"));
        let raw =
            std::fs::read_to_string(&path).map_err(|e| format!("cannot read routine: {e}"))?;
        let r = routine::parse(slug, path.clone(), &raw);
        let next = paused.unwrap_or(!r.paused);
        let updated =
            routine::set_frontmatter_field(&raw, "paused", if next { "true" } else { "false" });
        paths::write_atomic(&path, updated.as_bytes()).map_err(|e| e.to_string())?;
        self.bump();
        Ok(next)
    }

    /// Marks one run or all runs as read.
    pub fn mark_read(&self, slug: Option<&str>, run_id: Option<&str>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        let slugs: Vec<String> = match slug {
            Some(s) => vec![s.to_string()],
            None => st.runs.keys().cloned().collect(),
        };
        for s in slugs {
            if let Some(list) = st.runs.get_mut(&s) {
                let mut dirty = false;
                for r in list.iter_mut() {
                    if run_id.is_none_or(|id| r.id == id) && r.unread {
                        r.unread = false;
                        dirty = true;
                        changed = true;
                    }
                }
                if dirty {
                    let _ = save_runs_file(&self.runs_dir, &s, list);
                }
            }
        }
        if changed {
            drop(st);
            self.bump();
        }
    }

    /// Saves a new or updated routine Markdown file.
    pub fn save_routine(&self, slug_raw: &str, content: &str) -> Result<String, String> {
        let slug = paths::safe_slug(slug_raw);
        std::fs::create_dir_all(&self.routines_dir).map_err(|e| e.to_string())?;
        let path = self.routines_dir.join(format!("{slug}.md"));
        paths::write_atomic(&path, content.as_bytes()).map_err(|e| e.to_string())?;
        self.bump();
        Ok(slug)
    }

    /// Deletes a routine Markdown file (leaves cached run history cleaned up).
    pub fn delete_routine(&self, slug: &str) -> Result<(), String> {
        let path = self.routines_dir.join(format!("{slug}.md"));
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.runs.remove(slug);
        st.last_checked.remove(slug);
        let _ = std::fs::remove_dir_all(self.runs_dir.join(slug));
        drop(st);
        self.bump();
        Ok(())
    }

    /// Opens a run's isolated Git worktree in a new Herdr Space.
    pub fn open_worktree(&self, slug: &str, run_id: &str) -> Result<String, String> {
        let wt = self
            .get_worktree(slug, run_id)
            .ok_or("run has no worktree")?;
        if !Path::new(&wt).is_dir() {
            return Err(format!("worktree no longer exists: {wt}"));
        }
        let herdr = paths::herdr_app_bin();
        let body = json!({"folder": wt, "name": format!("{slug} (worktree)")}).to_string();
        let out = Command::new(&herdr)
            .args(["do", "space.new", &body])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("herdr-app failed: {e}"))?;
        if out.status.success() {
            Ok(format!("Opened {wt} in a new Herdr space"))
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    /// Removes a run's isolated Git worktree and deletes its branch.
    pub fn discard_worktree(&self, slug: &str, run_id: &str) -> Result<String, String> {
        let (wt, branch) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let run = st
                .runs
                .get(slug)
                .and_then(|l| l.iter().find(|r| r.id == run_id))
                .ok_or("run not found")?;
            (
                run.worktree_path.clone().ok_or("run has no worktree")?,
                run.worktree_branch.clone(),
            )
        };
        let routines = routine::load_all(&self.routines_dir);
        let repo_cwd = routines
            .into_iter()
            .find(|r| r.slug == slug)
            .map(|r| r.cwd)
            .unwrap_or_default();
        if !repo_cwd.is_empty() && Path::new(&repo_cwd).is_dir() {
            let _ = Command::new("git")
                .args(["-C", &repo_cwd, "worktree", "remove", "--force", &wt])
                .output();
            if let Some(b) = &branch {
                let _ = Command::new("git")
                    .args(["-C", &repo_cwd, "branch", "-D", b])
                    .output();
            }
        }
        let _ = std::fs::remove_dir_all(&wt);
        self.mutate_run(slug, run_id, |run| {
            run.worktree_path = None;
            run.worktree_branch = None;
        });
        Ok("Worktree discarded".into())
    }

    /// Reads the Markdown output file for a completed step.
    pub fn read_output(
        &self,
        slug: &str,
        run_id: &str,
        step_index: usize,
    ) -> Result<String, String> {
        let path = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.runs
                .get(slug)
                .and_then(|l| l.iter().find(|r| r.id == run_id))
                .and_then(|r| r.steps.get(step_index))
                .and_then(|s| s.output_path.clone())
                .ok_or("no output recorded for this step")?
        };
        std::fs::read_to_string(&path).map_err(|e| format!("cannot read output: {e}"))
    }

    /// Builds the full JSON view model pushed to the Routines UI and Orca Bell.
    pub fn view_json(&self) -> Value {
        let now = paths::now_ms();
        let cutoff = now.saturating_sub(WEEK_MS);
        let routines = routine::load_all(&self.routines_dir);
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());

        let mut week_ok = 0u64;
        let mut week_failed = 0u64;
        let mut week_waiting = 0u64;
        let mut week_cost = 0.0f64;
        let mut unread_count = 0u64;
        let mut pending_asks: Vec<Value> = Vec::new();
        let mut inbox_runs: Vec<Value> = Vec::new();

        let items: Vec<Value> = routines
            .iter()
            .map(|r| {
                let runs = st.runs.get(&r.slug).cloned().unwrap_or_default();
                let last_check = st.last_checked.get(&r.slug).copied().unwrap_or(now);
                let next = match (&r.when, &r.zone) {
                    (Ok(w), Ok(z)) if !r.paused => {
                        schedule::next_runs(w, z, last_check.max(now), 3)
                    }
                    _ => Vec::new(),
                };
                let mut r_cost = 0.0f64;
                for run in &runs {
                    if run.started_at >= cutoff {
                        r_cost += run.cost_usd;
                        match run.status.as_str() {
                            "ok" => week_ok += 1,
                            "failed" => week_failed += 1,
                            "waiting_approval" => week_waiting += 1,
                            _ => {}
                        }
                    }
                    if run.unread {
                        unread_count += 1;
                    }
                    if let Some(ask) = &run.pending_ask {
                        pending_asks.push(json!({
                            "slug": r.slug,
                            "routine_name": r.name,
                            "run_id": run.id,
                            "cwd": r.cwd,
                            "worktree_path": run.worktree_path,
                            "ask": ask,
                        }));
                    }
                    if run.unread || run.status == "waiting_approval" {
                        inbox_runs.push(json!({
                            "id": run.id,
                            "slug": r.slug,
                            "routine_name": r.name,
                            "cwd": r.cwd,
                            "status": run.status,
                            "outcome_note": run.outcome_note,
                            "started_at": run.started_at,
                            "finished_at": run.finished_at,
                            "unread": run.unread,
                            "pending_ask": run.pending_ask,
                            "worktree_path": run.worktree_path,
                            "steps": run.steps,
                        }));
                    }
                }
                week_cost += r_cost;

                let state_word = if r.when.is_err() || r.zone.is_err() {
                    "broken"
                } else if r.paused {
                    "paused"
                } else if let Some(latest) = runs.first() {
                    latest.status.as_str()
                } else {
                    "never"
                };

                json!({
                    "slug": r.slug,
                    "name": r.name,
                    "path": r.path.to_string_lossy(),
                    "when": r.when_text,
                    "when_error": r.when.as_ref().err(),
                    "tz": r.tz,
                    "tz_error": r.zone.as_ref().err(),
                    "engine": r.engine,
                    "agent": r.agent,
                    "model": r.model,
                    "cwd": r.cwd,
                    "worktree": r.worktree != WorktreeMode::Off,
                    "worktree_mode": r.worktree,
                    "precheck": r.precheck,
                    "budget_usd": r.budget_usd,
                    "week_cost_usd": r_cost,
                    "notify": r.notify,
                    "paused": r.paused,
                    "state": state_word,
                    "steps_def": r.steps,
                    "next_runs": next,
                    "raw": r.raw,
                    "runs": runs.iter().take(15).collect::<Vec<_>>(),
                })
            })
            .collect();

        inbox_runs.sort_by(|a, b| b["started_at"].as_u64().cmp(&a["started_at"].as_u64()));

        json!({
            "version": self.version(),
            "now": now,
            "routines_dir": self.routines_dir.to_string_lossy(),
            "tiles": {
                "total": routines.len(),
                "ok": week_ok,
                "failed": week_failed,
                "waiting": week_waiting,
                "unread": unread_count,
                "cost_usd": week_cost,
            },
            "pending_asks": pending_asks,
            "inbox": inbox_runs,
            "routines": items,
        })
    }

    fn get_worktree(&self, slug: &str, run_id: &str) -> Option<String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.runs
            .get(slug)
            .and_then(|l| l.iter().find(|r| r.id == run_id))
            .and_then(|r| r.worktree_path.clone())
    }

    fn is_cancelled(&self, slug: &str, run_id: &str) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.cancelled
            .contains(&(slug.to_string(), run_id.to_string()))
    }

    fn mutate_run(&self, slug: &str, run_id: &str, f: impl FnOnce(&mut RunRecord)) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(list) = st.runs.get_mut(slug)
                && let Some(run) = list.iter_mut().find(|r| r.id == run_id)
            {
                f(run);
                let _ = save_runs_file(&self.runs_dir, slug, list);
            }
        }
        self.bump();
    }

    fn finish_run(
        &self,
        slug: &str,
        run_id: &str,
        status: &str,
        note: impl Into<String>,
        policy: NotifyPolicy,
    ) {
        let now = paths::now_ms();
        let note = note.into();
        let unread = match policy {
            NotifyPolicy::Never => false,
            NotifyPolicy::Failed => status == "failed",
            NotifyPolicy::Always => matches!(status, "ok" | "failed"),
        };
        self.mutate_run(slug, run_id, |run| {
            run.status = status.into();
            run.outcome_note = note;
            run.finished_at = Some(now);
            run.unread = unread;
            run.pending_ask = None;
            run.pid = None;
        });
    }
}

struct StepOutput {
    text: String,
    cost_usd: f64,
}

struct ExecSpec<'a> {
    engine: StepKind,
    agent: &'a str,
    model: &'a str,
    tools: &'a [String],
    prompt: &'a str,
    cwd: &'a Path,
    timeout: Duration,
}

fn execute_step(spec: &ExecSpec<'_>, on_pid: impl FnOnce(u32)) -> Result<StepOutput, String> {
    match spec.engine {
        StepKind::Shell => {
            let (code, text) =
                run_process_capture("sh", &["-c", spec.prompt], spec.cwd, spec.timeout, on_pid)?;
            if code == 0 {
                Ok(StepOutput {
                    text,
                    cost_usd: 0.0,
                })
            } else {
                Err(format!("Shell exited {code}:\n{text}"))
            }
        }
        StepKind::Agent => match spec.agent {
            "codex" => {
                let mut args = vec!["exec".to_string()];
                if !spec.model.is_empty() {
                    args.extend(["-m".into(), spec.model.to_string()]);
                }
                args.push(spec.prompt.to_string());
                let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let (code, text) =
                    run_process_capture("codex", &arg_refs, spec.cwd, spec.timeout, on_pid)?;
                if code == 0 {
                    Ok(StepOutput {
                        text,
                        cost_usd: 0.0,
                    })
                } else {
                    Err(format!("codex exited {code}:\n{text}"))
                }
            }
            _ => {
                // Default: Claude Code headless mode.
                let mut args = vec![
                    "-p".to_string(),
                    spec.prompt.to_string(),
                    "--output-format".into(),
                    "json".into(),
                ];
                if !spec.model.is_empty() {
                    args.extend(["--model".into(), spec.model.to_string()]);
                }
                if !spec.tools.is_empty() {
                    args.extend(["--allowedTools".into(), spec.tools.join(",")]);
                }
                let bin = if spec.agent.is_empty() {
                    "claude"
                } else {
                    spec.agent
                };
                let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let (code, raw) =
                    run_process_capture(bin, &arg_refs, spec.cwd, spec.timeout, on_pid)?;
                if code != 0 {
                    return Err(format!("{bin} exited {code}:\n{raw}"));
                }
                if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                    let text = parsed["result"].as_str().map(str::to_string).unwrap_or(raw);
                    let cost_usd = parsed["total_cost_usd"].as_f64().unwrap_or(0.0);
                    Ok(StepOutput { text, cost_usd })
                } else {
                    Ok(StepOutput {
                        text: raw,
                        cost_usd: 0.0,
                    })
                }
            }
        },
    }
}

fn routines_fingerprint(dir: &Path) -> Vec<(String, u64, u128)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Ok(meta) = entry.metadata() {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            out.push((name, meta.len(), mtime));
        }
    }
    out.sort();
    out
}

fn has_git_head(dir: &Path) -> bool {
    Command::new("git")
        .args([
            "-C",
            &dir.to_string_lossy(),
            "rev-parse",
            "--verify",
            "HEAD",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn create_worktree(
    repo_cwd: &Path,
    worktrees_dir: &Path,
    slug: &str,
    run_id: &str,
) -> Result<(PathBuf, String), String> {
    std::fs::create_dir_all(worktrees_dir).map_err(|e| e.to_string())?;
    let wt_path = worktrees_dir.join(format!("{slug}-{run_id}"));
    let branch = format!("auto/{slug}-{run_id}");
    let out = Command::new("git")
        .args([
            "-C",
            &repo_cwd.to_string_lossy(),
            "worktree",
            "add",
            "-b",
            &branch,
            &wt_path.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok((wt_path, branch))
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn run_process_capture(
    program: &str,
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    on_pid: impl FnOnce(u32),
) -> Result<(i32, String), String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .env_remove("HC_TERMINAL_ID")
        .env_remove("HC_TERMINAL_SOCKET")
        .env_remove("HC_SCOPE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and isolates the child into its own process group.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("could not start {program}: {e}"))?;
    let pid = child.id();
    on_pid(pid);

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });

    match rx.recv_timeout(timeout) {
        Ok(Ok(out)) => {
            let code = out.status.code().unwrap_or(1);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let combined = if stderr.trim().is_empty() {
                stdout.trim().to_string()
            } else if stdout.trim().is_empty() {
                stderr.trim().to_string()
            } else {
                format!("{}\n{}", stdout.trim(), stderr.trim())
            };
            Ok((code, combined))
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => {
            kill_group(pid);
            Err(format!("timed out after {}s", timeout.as_secs()))
        }
    }
}

fn kill_group(pid: u32) {
    #[cfg(unix)]
    // SAFETY: terminates the isolated process group we created with setsid().
    unsafe {
        libc::kill(-(pid as i32), libc::SIGTERM);
        std::thread::sleep(Duration::from_millis(150));
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    // SAFETY: signal 0 checks process existence without delivering a signal.
    unsafe {
        libc::kill(pid as i32, 0) == 0
    }
}

fn push_run(runs_dir: &Path, st: &mut State, rec: RunRecord) {
    let slug = rec.slug.clone();
    let list = st.runs.entry(slug.clone()).or_default();
    list.insert(0, rec);
    list.truncate(KEEP_RUNS);
    let _ = save_runs_file(runs_dir, &slug, list);
}

fn save_runs_file(runs_dir: &Path, slug: &str, list: &[RunRecord]) -> std::io::Result<()> {
    let path = runs_dir.join(slug).join("runs.json");
    let val = serde_json::to_value(list)?;
    paths::write_json(&path, &val)
}

fn is_nothing_to_do(text: &str) -> bool {
    let t = text.trim();
    t.is_empty()
        || t.eq_ignore_ascii_case("NOTHING_TO_DO")
        || t.lines()
            .any(|l| l.trim().eq_ignore_ascii_case("NOTHING_TO_DO"))
}

fn is_rejection(choice: &str) -> bool {
    let c = choice.trim().to_lowercase();
    matches!(
        c.as_str(),
        "skip" | "cancel" | "no" | "reject" | "abort" | "stop"
    ) || c.starts_with("skip ")
}

fn first_lines(text: &str, n: usize) -> String {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(n)
        .collect::<Vec<_>>()
        .join(" · ")
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut s: String = text.chars().take(max).collect();
        s.push_str("\n…(truncated)");
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "flightdeck-test-{label}-{}-{}",
            std::process::id(),
            paths::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn durable_two_step_shell_routine_pauses_at_ask_and_resumes_after_approval() {
        let root = temp_dir("ask-flow");
        let rdir = root.join("routines");
        let cdir = root.join("runs");
        let wdir = root.join("wt");
        let work = root.join("repo");
        std::fs::create_dir_all(&rdir).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        let md = format!(
            "---\nname: Two step test\nwhen: manual\ncwd: {}\n---\n\n\
             <!-- step: check | agent: shell -->\necho 'Found 2 outdated packages'\n\n\
             <!-- ask: Apply upgrade? | choices: Upgrade, Skip | timeout: 60m -->\n\n\
             <!-- step: apply | agent: shell -->\necho 'Applied upgrades' > done.txt && echo 'Done!'\n",
            work.display()
        );
        std::fs::write(rdir.join("two-step.md"), md).unwrap();

        let runner = Runner::new(rdir.clone(), cdir.clone(), wdir.clone());
        let run_id = runner.run_now("two-step").unwrap();

        // Wait until it pauses at waiting_approval.
        let start = Instant::now();
        loop {
            let v = runner.view_json();
            let status = v["routines"][0]["runs"][0]["status"].as_str().unwrap_or("");
            if status == "waiting_approval" {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "never reached waiting_approval: {v}"
            );
            std::thread::sleep(Duration::from_millis(40));
        }

        // Simulate hub restart: construct a brand-new Runner reading the same cache directory.
        let restarted = Runner::new(rdir.clone(), cdir.clone(), wdir.clone());
        let v_after = restarted.view_json();
        assert_eq!(
            v_after["routines"][0]["runs"][0]["status"],
            "waiting_approval"
        );
        assert_eq!(v_after["pending_asks"].as_array().unwrap().len(), 1);
        assert!(
            !work.join("done.txt").exists(),
            "step 2 must not run before approval"
        );

        // Approve the ask gate.
        restarted
            .answer_ask("two-step", &run_id, "Upgrade", Some("go ahead"))
            .unwrap();

        let start2 = Instant::now();
        loop {
            let v = restarted.view_json();
            let status = v["routines"][0]["runs"][0]["status"].as_str().unwrap_or("");
            if status == "ok" {
                break;
            }
            assert!(
                start2.elapsed() < Duration::from_secs(5),
                "never finished after approval: {v}"
            );
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(
            work.join("done.txt").exists(),
            "step 2 should have executed"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stop_if_empty_skips_ask_and_remaining_steps() {
        let root = temp_dir("stop-empty");
        let rdir = root.join("routines");
        let cdir = root.join("runs");
        let wdir = root.join("wt");
        let work = root.join("repo");
        std::fs::create_dir_all(&rdir).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        let md = format!(
            "---\nname: Clean check\nwhen: manual\ncwd: {}\n---\n\n\
             <!-- step: audit | agent: shell | stop_if_empty: true -->\necho 'NOTHING_TO_DO'\n\n\
             <!-- ask: Continue? | choices: Yes, Skip -->\n\n\
             <!-- step: next | agent: shell -->\necho 'should not run'\n",
            work.display()
        );
        std::fs::write(rdir.join("clean.md"), md).unwrap();

        let runner = Runner::new(rdir, cdir, wdir);
        runner.run_now("clean").unwrap();

        let start = Instant::now();
        loop {
            let v = runner.view_json();
            let status = v["routines"][0]["runs"][0]["status"].as_str().unwrap_or("");
            if status == "stopped" {
                assert!(v["pending_asks"].as_array().unwrap().is_empty());
                assert_eq!(v["routines"][0]["runs"][0]["steps"][1]["status"], "skipped");
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "did not stop early: {v}"
            );
            std::thread::sleep(Duration::from_millis(40));
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hot_reload_bumps_version_when_routine_file_edited_externally() {
        let root = temp_dir("hot-reload");
        let rdir = root.join("routines");
        let cdir = root.join("runs");
        let wdir = root.join("wt");
        std::fs::create_dir_all(&rdir).unwrap();

        let runner = Runner::new(rdir.clone(), cdir, wdir);
        let now = paths::now_ms();
        let v0 = runner.version();

        // No file changes -> no spurious version bump.
        runner.tick(now);
        assert_eq!(runner.version(), v0);

        // External file creation triggers hot-reload bump.
        let file = rdir.join("health.md");
        std::fs::write(
            &file,
            "---\nname: Health\nwhen: hourly\nrun: shell\npaused: true\n---\n\necho ok\n",
        )
        .unwrap();
        runner.tick(now + 5_000);
        let v1 = runner.version();
        assert!(v1 > v0, "expected version bump after external file create");
        assert_eq!(runner.view_json()["routines"][0]["when"], "hourly");

        // External file edit triggers another bump and updates schedule in view.
        std::fs::write(
            &file,
            "---\nname: Health\nwhen: daily 08:30\nrun: shell\npaused: true\n---\n\necho ok 2\n",
        )
        .unwrap();
        runner.tick(now + 10_000);
        let v2 = runner.version();
        assert!(v2 > v1, "expected version bump after external file edit");
        assert_eq!(runner.view_json()["routines"][0]["when"], "daily 08:30");

        // Next idle tick does not bump again.
        runner.tick(now + 15_000);
        assert_eq!(runner.version(), v2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_routine_auto_creates_isolated_git_worktree_by_default() {
        let root = temp_dir("auto-wt");
        let rdir = root.join("routines");
        let cdir = root.join("runs");
        let wdir = root.join("wt");
        let repo = root.join("repo");
        std::fs::create_dir_all(&rdir).unwrap();
        std::fs::create_dir_all(&repo).unwrap();

        // Initialize a real temporary Git repository with one commit.
        let git = |args: &[&str]| {
            let st = Command::new("git")
                .current_dir(&repo)
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        git(&["init"]);
        git(&["config", "user.email", "dev@acme.test"]);
        git(&["config", "user.name", "Acme Dev"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&["add", "README.md"]);
        git(&["commit", "-m", "init"]);

        // Create a tiny executable fake agent CLI that writes a file into its working directory
        // and outputs Claude-compatible JSON.
        let fake_agent = root.join("fake-agent.sh");
        std::fs::write(
            &fake_agent,
            "#!/bin/sh\necho 'touched' > agent-edit.txt\nprintf '{\"result\":\"Updated in isolated worktree\",\"total_cost_usd\":0.01}\\n'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_agent).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_agent, perms).unwrap();
        }

        // Notice: NO `worktree:` line in frontmatter — agent routines isolate automatically!
        let md = format!(
            "---\nname: Auto worktree\nwhen: manual\nagent: {}\ncwd: {}\n---\n\nCheck repo.\n",
            fake_agent.display(),
            repo.display()
        );
        std::fs::write(rdir.join("auto-wt.md"), md).unwrap();

        let runner = Runner::new(rdir, cdir, wdir);
        let run_id = runner.run_now("auto-wt").unwrap();

        let start = Instant::now();
        let wt_path: String;
        loop {
            let v = runner.view_json();
            let run = &v["routines"][0]["runs"][0];
            if run["status"] == "ok" {
                wt_path = run["worktree_path"]
                    .as_str()
                    .expect("expected automatic git worktree path")
                    .to_string();
                assert!(
                    run["worktree_branch"]
                        .as_str()
                        .unwrap_or("")
                        .starts_with("auto/auto-wt-")
                );
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "run did not finish: {v}"
            );
            std::thread::sleep(Duration::from_millis(40));
        }

        // Edit happened ONLY in the isolated worktree, leaving the main repo untouched.
        assert!(Path::new(&wt_path).join("agent-edit.txt").exists());
        assert!(!repo.join("agent-edit.txt").exists());

        // Discarding cleans up the worktree folder cleanly.
        runner.discard_worktree("auto-wt", &run_id).unwrap();
        assert!(!Path::new(&wt_path).exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
