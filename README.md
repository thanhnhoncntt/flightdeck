# Flightdeck

Lightweight companion for the [Herdr](https://herdr.dev) desktop app built around four focused tools without touching Herdr's native speed, sidebar, or remote sub-sessions:

1. **Thin Native Layout (`flightdeck.json`)**: Clones Herdr's native `main.json` (`sheet-side`, `sheet-tabs`, `sheet-pane`, `files`, `changes`) and adds a compact 132px `[Board | Swarm | Routines | Bell]` bar on the right of the tab strip.
2. **Multi-Project Board (v0.6)** *(Rust hub + GPUI Kanban & List)*: Tracks local, unified 2-Mac hybrid, and bridged remote workspaces from per-project `.flightdeck/{project.json, board.json, tasks/<id>.json}` with canonical git `project_key` checkout unification, offline-safe private Git `state_repo` 3-way sync (`board sync-state` + instant peer poke), full secret-free remote export (`board export`) and argv-validated remote RPC proxy, stepped graphite **Board / List** UI with stage pipeline filter and soft ticket-to-agent matching, read-only project auto-detection, 5 workflow templates (`simple`, `multi-repo-pr`, `multi-repo-mr`, `monorepo-ui`, `shared-trunk`), an isolated 4-workspace demo board, PO Plan & Split batch card creation (`board batch`), PO visual proof (3-line `Changed`/`Verified`/`Risk` summary + inline full-color screenshot previews), bounded approval `gate_hook` actions, **3-Mode Orchestration** (`observer`, Wake-on-Event `coordinator` with `ask` / `reply` / `followup` / `spawn-coordinator` / `inbox`, and hands-free `autopilot`), 2-way GitHub Issues sync (`board sync-gh`), SHA-pinned evidence gates, worktree-preserving bounces with a loop circuit breaker (`max_attempts`), a unified **Needs you** review queue, branch file-overlap checks, temp-index scoped trunk commits, and atomic `--force-with-lease` multi-PC state claims.
3. **Swarm Graph** *(pure JS, 0 polling)*: Panorama-style recursive depth columns showing every local and remote root agent plus nested child sub-sessions (`agents()` + `terminals()`), synced with the shared Focus Context (`All spaces | Company | Personal | <workspace>`), with `j`/`k` navigation, `Enter` focus, and `p` peek.
4. **Orca-Style Notifications Bell & Inbox** *(pure JS + macOS Dock badge)*: Aggregates agent completions/asks/errors, routine approvals, and board gates into one focus-aware popover with out-of-focus delivery muting, jump-to-pane/card/peek, inline quick-approve, **Mark unread**, per-category tuning (`system` / `sound` / `chip` / `off`), custom sound + volume (`afplay`), per-workspace mute, and per-machine opt-out filters.
5. **T3-Style Durable Multi-Step Routines** *(tiny single-crate Rust daemon `flightdeck hub`)*: Scheduled Markdown routines in `~/.config/flightdeck/routines/*.md` with prechecks, weekly budget caps, isolated Git worktrees, per-step agent/model handoff, `stop_if_empty`, step checkpoints, and durable `<!-- ask: ... -->` approval gates you can answer right inside the Bell popover.

## Build & Install

```sh
cargo build --release
mkdir -p ~/.local/bin
ln -sfn "$PWD/target/release/flightdeck" ~/.local/bin/flightdeck
flightdeck app install --switch
flightdeck hub start
```

Create a starter 2-step T3-style routine (paused by default so you can edit it first):

```sh
flightdeck routines init t3-approval audit-and-upgrade ~/Projects/your-repo
```

## Multi-Project Board (v0.6)

Flightdeck Board uses a 3-layer file layout with live 5s hot-reload, 10s opt-in Autopilot scheduling, 15s remote workspace refresh, and 20s Hybrid Git `state_repo` sync in `flightdeck hub`:

- **Machine config** (`~/.config/flightdeck/machine.json`): host identity (`machine_id`, `hc_name`), `max_swarms`, hardware `capabilities`, `heavy_lock` path, optional private `state_repo` (via `flightdeck machine set-state-repo`), and named auth `profiles`.
- **Workspace index** (`~/.config/flightdeck/workspaces.json`): registered local directories and bridged remote workspaces (`machine` + `remote_ws_id`). Local and remote checkouts sharing the same git `project_key` automatically unify into one workspace with a `Run on` checkout selector.
- **Per-project board** (`<repo>/.flightdeck/{project.json, board.json, tasks/<id>.json}`): workflow manifest (including opt-in `autopilot*`, `gh_repo`, and maintainer-applied `gh_label`), customizable columns with optional bounded `gate_hook` on gate columns, and durable task cards.

### CLI & Agent Guide

Print the embedded agent skill guide (modeled after `herdr-app --skill`):

```sh
flightdeck --skill
```

Discovery, setup, Hybrid 2-Mac state sync, remote bridging, and bounded customization:

```sh
flightdeck machine init
flightdeck machine show
flightdeck machine set-state-repo git@github.com:org/flightdeck-state.git
flightdeck machine set-max-swarms 4

# Inspect a folder read-only, check schema bounds, or read a single-workspace snapshot (no secrets)
flightdeck board detect ~/Projects/acme
flightdeck board schema
flightdeck board context acme
flightdeck board export acme

# Initialize local boards, bridge a remote Herdr machine, or opt in to Hybrid state_repo sync
flightdeck board init multi-repo-pr ~/Projects/acme "Acme Core"
flightdeck board register ~/Projects/other-repo
flightdeck board register-remote macbook-remote acme /Users/dev/Projects/acme
flightdeck board patch acme '{"sync_enabled":true}'
flightdeck board sync-state acme   # or omit <ws> to sync all opted-in workspaces
flightdeck board demo            # load 4 isolated sample workspaces under ~/.cache/flightdeck/demo
flightdeck board demo --clear    # remove only demo workspaces

# Validate before writing with --dry-run
flightdeck board patch acme '{"max_attempts":4}' --dry-run
flightdeck board columns-set acme @columns.json --dry-run
flightdeck board sync-gh acme --dry-run
```

Task lifecycle, batch planning, Autopilot, review loops, and Git execution:

```sh
flightdeck board create acme "Add idempotency keys" --scope api,web
flightdeck board batch acme '[{"title":"Schema","scopes":["api"]},{"title":"UI","needs":["T-1"]}]'
flightdeck board run acme T-1 --tool claude
flightdeck board report acme T-1 --verdict pass --sha deadbeef \
  --changed "Added idempotency middleware" --verified "cargo test 21/21" --risk "Low"
flightdeck board move acme T-1 review
flightdeck board bounce acme T-1 "Add overflow regression test"
flightdeck board revalidate acme T-1 --sha deadbeef --summary "cargo test passed"
flightdeck board approve acme T-1 --run-hook
flightdeck board resume acme T-1
flightdeck board delete acme T-1
flightdeck board mode acme coordinator --coordinator nhons-macbook-pro/t112
flightdeck board spawn-coordinator acme --tool claude
flightdeck board ask acme T-1 "Use strict null check?" --from "$HC_TERMINAL_ID"
flightdeck board reply acme T-1 ask-1 "Yes, enforce strict null check"
flightdeck board reply acme T-1 ask-2 --escalate
flightdeck board followup acme T-1 "Add edge case test for empty payload"
flightdeck board inbox acme
flightdeck board autopilot acme on
flightdeck board autopilot acme tick --dry-run
flightdeck board overlaps acme

# Multi-PC claims & scoped shared-trunk commits
flightdeck board claim git@github.com:org/flightdeck-state.git acme/T-1 900
flightdeck board release git@github.com:org/flightdeck-state.git acme/T-1
flightdeck board commit-trunk ~/Projects/shop-trunk "feat: leased slice" src/a.ts src/b.ts
```

When `HC_TERMINAL_ID` is present in the environment, `board approve`, `board move`, `board resume`, `board delete`, `board patch`, `board columns-set`, `board mode`, `board followup`, and `board autopilot` automatically run as `agent` (refusing `--human` / `--actor human` overrides) so coding agents cannot self-approve human gates, switch orchestration modes or enable `autopilot`, set or mutate `gh_repo` or `gate_hook`, clear circuit-breaker holds, raise `max_attempts`, or weaken existing gate columns.

## T3-Style Multi-Step Routine Syntax

Save any `*.md` file under `~/.config/flightdeck/routines/`:

```markdown
---
name: Dependency audit & upgrade
when: weekdays 09:00
cwd: ~/Projects/acme-api
worktree: true
precheck: git fetch --quiet
budget: $3/week
notify: always
---

<!-- step: audit | agent: claude | model: sonnet | stop_if_empty: true -->
Audit outdated dependencies without editing files. Reply NOTHING_TO_DO if everything is current.

<!-- ask: Apply recommended upgrades? | choices: Apply fixes, Skip | timeout: 24h -->

<!-- step: apply | agent: codex | model: o3 -->
Implement the approved upgrades in this isolated worktree, run tests, and summarize changes.
```

## Verify

```sh
sh scripts/check.sh
```

## Uninstall

```sh
flightdeck hub stop
flightdeck app uninstall
```
