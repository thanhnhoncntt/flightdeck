//! Routine Markdown parser supporting both single-step routines and T3-style multi-step
//! pipelines with per-step agent/model handoff, `stop_if_empty`, and human-in-the-loop `ask` gates.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths;
use crate::schedule::{self, When, Zone};

/// Execution engine for a routine step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    Agent,
    Shell,
}

/// Policy controlling isolated Git worktree creation for a routine run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorktreeMode {
    /// Automatically isolate in a Git worktree when `cwd` is a Git repository with a HEAD commit.
    Auto,
    /// Always create a Git worktree (fails if `cwd` is not a Git repository).
    Always,
    /// Run directly inside `cwd` without creating a worktree.
    Off,
}

/// Notification policy for finished runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyPolicy {
    Always,
    Failed,
    Never,
}

/// One step in a routine pipeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum StepDef {
    /// Runs an agent prompt or shell script, optionally overriding agent/model for handoff.
    Exec {
        name: String,
        engine: StepKind,
        agent: String,
        model: String,
        tools: Vec<String>,
        stop_if_empty: bool,
        prompt: String,
    },
    /// Pauses the durable run for a human approval choice surfaced in Orca Bell & Routines UI.
    Ask {
        name: String,
        title: String,
        choices: Vec<String>,
        timeout_mins: u64,
    },
}

/// A parsed routine definition loaded from `~/.config/flightdeck/routines/<slug>.md`.
#[derive(Clone, Debug)]
pub struct Routine {
    pub slug: String,
    pub path: PathBuf,
    pub name: String,
    pub when_text: String,
    pub when: Result<When, String>,
    pub tz: String,
    pub zone: Result<Zone, String>,
    pub engine: StepKind,
    pub agent: String,
    pub model: String,
    pub cwd: String,
    pub worktree: WorktreeMode,
    pub precheck: String,
    pub timeout_mins: u64,
    pub budget_usd: Option<f64>,
    pub catch_up_mins: u64,
    pub notify: NotifyPolicy,
    pub paused: bool,
    pub raw: String,
    pub steps: Vec<StepDef>,
}

/// Splits optional `--- ... ---` YAML-like frontmatter from the Markdown body.
pub fn split_frontmatter(text: &str) -> (Vec<(String, String)>, String) {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (Vec::new(), text.trim().to_string());
    }
    let mut fields = Vec::new();
    let mut body = Vec::new();
    let mut in_head = true;
    for line in lines {
        if in_head {
            if line.trim() == "---" {
                in_head = false;
            } else if let Some((k, v)) = line.split_once(':') {
                fields.push((k.trim().to_lowercase(), v.trim().to_string()));
            }
        } else {
            body.push(line);
        }
    }
    if in_head {
        return (Vec::new(), text.trim().to_string());
    }
    (fields, body.join("\n").trim().to_string())
}

/// Updates or inserts a single frontmatter key while preserving body and other keys.
pub fn set_frontmatter_field(text: &str, key: &str, value: &str) -> String {
    let (fields, body) = split_frontmatter(text);
    let mut out = vec!["---".to_string()];
    let mut found = false;
    for (k, v) in fields {
        if k == key {
            out.push(format!("{key}: {value}"));
            found = true;
        } else {
            out.push(format!("{k}: {v}"));
        }
    }
    if !found {
        out.push(format!("{key}: {value}"));
    }
    out.push("---".into());
    out.push(String::new());
    out.push(body);
    let mut joined = out.join("\n");
    joined.push('\n');
    joined
}

fn parse_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_lowercase().as_str(),
        "true" | "yes" | "on" | "1"
    )
}

fn parse_worktree_mode(raw: &str, default_auto: bool) -> WorktreeMode {
    match raw.trim().to_lowercase().as_str() {
        "" | "auto" => {
            if default_auto {
                WorktreeMode::Auto
            } else {
                WorktreeMode::Off
            }
        }
        "true" | "yes" | "on" | "1" | "always" => WorktreeMode::Always,
        "false" | "no" | "off" | "0" | "never" => WorktreeMode::Off,
        _ => {
            if default_auto {
                WorktreeMode::Auto
            } else {
                WorktreeMode::Off
            }
        }
    }
}

fn parse_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_budget(raw: &str) -> Option<f64> {
    let s = raw.trim().trim_start_matches('$');
    let end = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    s[..end].parse::<f64>().ok().filter(|v| *v > 0.0)
}

fn parse_timeout_mins(raw: &str, default_mins: u64) -> u64 {
    let s = raw.trim().to_lowercase();
    if s.is_empty() {
        return default_mins;
    }
    if let Some(secs) = schedule::parse_duration_secs(&s) {
        return (secs / 60).max(1);
    }
    s.parse::<u64>()
        .ok()
        .filter(|v| *v > 0)
        .unwrap_or(default_mins)
}

fn parse_catch_up(raw: &str) -> u64 {
    let s = raw.trim().to_lowercase();
    match s.as_str() {
        "" => 12 * 60,
        "0" | "never" | "no" | "off" | "-1" => 0,
        _ => parse_timeout_mins(&s, 12 * 60),
    }
}

struct Directive<'a> {
    kind: &'a str,
    primary: &'a str,
    opts: Vec<(String, String)>,
}

struct PendingExec {
    name: String,
    engine: StepKind,
    agent: String,
    model: String,
    tools: Vec<String>,
    stop_if_empty: bool,
    lines: Vec<String>,
}

/// Parses an HTML directive comment like `<!-- step: audit | agent: claude | model: sonnet -->`
/// or `<!-- ask: Approve upgrade? | choices: Upgrade, Skip | timeout: 24h -->`.
fn parse_directive(line: &str) -> Option<Directive<'_>> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix("<!--")?.strip_suffix("-->")?.trim();
    let mut parts = inner.split('|').map(str::trim);
    let first = parts.next()?;
    let (kind, primary) = first.split_once(':')?;
    let kind = kind.trim();
    if !matches!(kind, "step" | "ask") {
        return None;
    }
    let mut opts = Vec::new();
    for p in parts {
        if let Some((k, v)) = p.split_once(':') {
            opts.push((k.trim().to_lowercase(), v.trim().to_string()));
        }
    }
    Some(Directive {
        kind,
        primary: primary.trim(),
        opts,
    })
}

fn parse_steps(
    body: &str,
    default_engine: StepKind,
    default_agent: &str,
    default_model: &str,
    default_tools: &[String],
) -> Vec<StepDef> {
    let has_directives = body.lines().any(|l| parse_directive(l).is_some());
    if !has_directives {
        return vec![StepDef::Exec {
            name: "run".into(),
            engine: default_engine,
            agent: default_agent.to_string(),
            model: default_model.to_string(),
            tools: default_tools.to_vec(),
            stop_if_empty: false,
            prompt: body.trim().to_string(),
        }];
    }

    let mut steps: Vec<StepDef> = Vec::new();
    let mut current_exec: Option<PendingExec> = None;
    let mut ask_count = 0usize;

    let flush = |cur: &mut Option<PendingExec>, out: &mut Vec<StepDef>| {
        if let Some(p) = cur.take() {
            out.push(StepDef::Exec {
                name: p.name,
                engine: p.engine,
                agent: p.agent,
                model: p.model,
                tools: p.tools,
                stop_if_empty: p.stop_if_empty,
                prompt: p.lines.join("\n").trim().to_string(),
            });
        }
    };

    for line in body.lines() {
        if let Some(dir) = parse_directive(line) {
            flush(&mut current_exec, &mut steps);
            let opt = |k: &str| {
                dir.opts
                    .iter()
                    .find(|(ok, _)| ok == k)
                    .map(|(_, v)| v.as_str())
                    .unwrap_or("")
            };
            if dir.kind == "step" {
                let name = if dir.primary.is_empty() {
                    format!("step-{}", steps.len() + 1)
                } else {
                    dir.primary.to_string()
                };
                let agent_raw = opt("agent");
                let (engine, agent) = if agent_raw.eq_ignore_ascii_case("shell")
                    || opt("run").eq_ignore_ascii_case("shell")
                {
                    (StepKind::Shell, String::new())
                } else if !agent_raw.is_empty() {
                    let normalized = if agent_raw.contains('/') {
                        agent_raw.to_string()
                    } else {
                        agent_raw.to_lowercase()
                    };
                    (StepKind::Agent, normalized)
                } else {
                    (default_engine, default_agent.to_string())
                };
                let model = if opt("model").is_empty() {
                    default_model.to_string()
                } else {
                    opt("model").to_string()
                };
                let tools = if opt("tools").is_empty() {
                    default_tools.to_vec()
                } else {
                    parse_list(opt("tools"))
                };
                let stop_if_empty = parse_bool(opt("stop_if_empty"));
                current_exec = Some(PendingExec {
                    name,
                    engine,
                    agent,
                    model,
                    tools,
                    stop_if_empty,
                    lines: Vec::new(),
                });
            } else if dir.kind == "ask" {
                ask_count += 1;
                let title = if dir.primary.is_empty() {
                    "Approve next step?".to_string()
                } else {
                    dir.primary.to_string()
                };
                let mut choices = parse_list(opt("choices"));
                if choices.is_empty() {
                    choices = vec!["Approve".into(), "Skip".into()];
                }
                let timeout_mins = parse_timeout_mins(opt("timeout"), 24 * 60);
                steps.push(StepDef::Ask {
                    name: format!("ask-{ask_count}"),
                    title,
                    choices,
                    timeout_mins,
                });
            }
        } else if let Some(ref mut cur) = current_exec {
            cur.lines.push(line.to_string());
        }
    }
    flush(&mut current_exec, &mut steps);
    steps
}

/// Parses a routine Markdown file from disk contents.
pub fn parse(slug: &str, path: PathBuf, raw: &str) -> Routine {
    let (fields, body) = split_frontmatter(raw);
    let get = |k: &str| {
        fields
            .iter()
            .rev()
            .find(|(fk, _)| fk == k)
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    };
    let name = if get("name").is_empty() {
        slug.replace('-', " ")
    } else {
        get("name").to_string()
    };
    let when_text = get("when").to_string();
    let when = schedule::parse_when(&when_text);
    let tz = get("tz").to_string();
    let zone = Zone::parse(&tz);
    let engine =
        if get("run").eq_ignore_ascii_case("shell") || get("agent").eq_ignore_ascii_case("shell") {
            StepKind::Shell
        } else {
            StepKind::Agent
        };
    let agent = if get("agent").is_empty() {
        "claude".to_string()
    } else if get("agent").contains('/') {
        get("agent").to_string()
    } else {
        get("agent").to_lowercase()
    };
    let model = get("model").to_string();
    let cwd = if get("cwd").is_empty() {
        paths::home().to_string_lossy().into_owned()
    } else {
        paths::expand_tilde(get("cwd"))
    };
    let tools = parse_list(get("tools"));
    let precheck = get("precheck").to_string();
    let timeout_mins = parse_timeout_mins(get("timeout"), 20);
    let budget_usd = parse_budget(get("budget"));
    let catch_up_mins = parse_catch_up(get("catch_up"));
    let notify = match get("notify").to_lowercase().as_str() {
        "failed" | "fail" | "errors" => NotifyPolicy::Failed,
        "never" | "off" | "none" => NotifyPolicy::Never,
        _ => NotifyPolicy::Always,
    };
    let paused = parse_bool(get("paused"));
    let steps = parse_steps(&body, engine, &agent, &model, &tools);
    let has_agent_step = steps.iter().any(|s| {
        matches!(
            s,
            StepDef::Exec {
                engine: StepKind::Agent,
                ..
            }
        )
    });
    let worktree = parse_worktree_mode(get("worktree"), has_agent_step);

    Routine {
        slug: slug.to_string(),
        path,
        name,
        when_text,
        when,
        tz,
        zone,
        engine,
        agent,
        model,
        cwd,
        worktree,
        precheck,
        timeout_mins,
        budget_usd,
        catch_up_mins,
        notify,
        paused,
        raw: raw.to_string(),
        steps,
    }
}

/// Loads all `*.md` routine definitions from `dir`, sorted alphabetically by slug.
pub fn load_all(dir: &Path) -> Vec<Routine> {
    let mut items = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return items;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(slug) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        if let Ok(raw) = std::fs::read_to_string(&path) {
            items.push(parse(&slug, path, &raw));
        }
    }
    items.sort_by(|a, b| a.slug.cmp(&b.slug));
    items
}

/// Built-in starter routine templates (including T3-style 2-step Audit -> Ask -> Apply).
pub fn template_content(kind: &str, name: &str, cwd: &str) -> String {
    let cwd = if cwd.trim().is_empty() {
        "~"
    } else {
        cwd.trim()
    };
    match kind {
        "t3-approval" => format!(
            r#"---
name: {name}
when: weekdays 09:00
cwd: {cwd}
worktree: true
precheck: git status --porcelain >/dev/null
budget: $3/week
notify: always
paused: true
---

<!-- step: audit | agent: claude | model: sonnet | stop_if_empty: true -->
Inspect this repository and list up to 5 high-impact maintenance items (failing tests, security issues, or stale TODOs) without modifying any files.
If nothing needs attention, reply ONLY with: NOTHING_TO_DO

<!-- ask: Apply the recommended fixes in an isolated worktree? | choices: Apply fixes, Skip | timeout: 24h -->

<!-- step: apply | agent: claude | model: sonnet -->
Implement the approved fixes cleanly in this worktree, run tests to verify, and reply with a short summary of what changed.
"#
        ),
        "shell" => format!(
            r#"---
name: {name}
when: hourly
cwd: {cwd}
run: shell
notify: failed
paused: true
---

echo "Health check at $(date)"
"#
        ),
        _ => format!(
            r#"---
name: {name}
when: daily 09:00
cwd: {cwd}
agent: claude
notify: always
paused: true
---

Summarize recent git activity from the last 24 hours in 5 concise bullet points.
"#
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_step_routine() {
        let md = "---\nname: Daily summary\nwhen: daily 09:00\nagent: claude\nmodel: sonnet\nbudget: $2/week\n---\n\nSummarize commits.\n";
        let r = parse("daily-summary", PathBuf::from("daily-summary.md"), md);
        assert_eq!(r.name, "Daily summary");
        assert_eq!(r.budget_usd, Some(2.0));
        assert_eq!(r.worktree, WorktreeMode::Auto);
        assert_eq!(r.steps.len(), 1);
        assert!(
            matches!(&r.steps[0], StepDef::Exec { name, prompt, .. } if name == "run" && prompt == "Summarize commits.")
        );
    }

    #[test]
    fn parses_t3_multi_step_routine_with_ask_and_handoff() {
        let md = r#"---
name: Dep upgrade
when: weekdays 09:00
worktree: true
---

<!-- step: audit | agent: claude | model: sonnet | stop_if_empty: true -->
Check outdated deps.

<!-- ask: Upgrade dependencies? | choices: Upgrade, Skip | timeout: 12h -->

<!-- step: upgrade | agent: codex | model: o3 -->
Apply the upgrades and run tests.
"#;
        let r = parse("dep-upgrade", PathBuf::from("dep-upgrade.md"), md);
        assert_eq!(r.worktree, WorktreeMode::Always);
        assert_eq!(r.steps.len(), 3);
        match &r.steps[0] {
            StepDef::Exec {
                name,
                agent,
                model,
                stop_if_empty,
                prompt,
                ..
            } => {
                assert_eq!(name, "audit");
                assert_eq!(agent, "claude");
                assert_eq!(model, "sonnet");
                assert!(*stop_if_empty);
                assert_eq!(prompt, "Check outdated deps.");
            }
            _ => panic!("expected exec step"),
        }
        match &r.steps[1] {
            StepDef::Ask {
                title,
                choices,
                timeout_mins,
                ..
            } => {
                assert_eq!(title, "Upgrade dependencies?");
                assert_eq!(choices, &vec!["Upgrade".to_string(), "Skip".to_string()]);
                assert_eq!(*timeout_mins, 720);
            }
            _ => panic!("expected ask step"),
        }
        match &r.steps[2] {
            StepDef::Exec {
                name, agent, model, ..
            } => {
                assert_eq!(name, "upgrade");
                assert_eq!(agent, "codex");
                assert_eq!(model, "o3");
            }
            _ => panic!("expected handoff exec step"),
        }
    }

    #[test]
    fn worktree_defaults_to_auto_for_agent_and_off_for_shell_or_opt_out() {
        let agent_default = parse(
            "a",
            PathBuf::from("a.md"),
            "---\nagent: claude\n---\nCheck.",
        );
        assert_eq!(agent_default.worktree, WorktreeMode::Auto);

        let agent_opt_out = parse(
            "b",
            PathBuf::from("b.md"),
            "---\nagent: claude\nworktree: false\n---\nCheck.",
        );
        assert_eq!(agent_opt_out.worktree, WorktreeMode::Off);

        let shell_default = parse("c", PathBuf::from("c.md"), "---\nrun: shell\n---\necho hi");
        assert_eq!(shell_default.worktree, WorktreeMode::Off);

        let shell_opt_in = parse(
            "d",
            PathBuf::from("d.md"),
            "---\nrun: shell\nworktree: true\n---\necho hi",
        );
        assert_eq!(shell_opt_in.worktree, WorktreeMode::Always);
    }
}
