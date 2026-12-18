//! Embedded agent skill guide printed by `flightdeck --skill`.

pub const SKILL_MD: &str = r#"# flightdeck: drive multi-project boards safely

Flightdeck tracks work per project under `<repo>/.flightdeck/{project.json, board.json, tasks/<id>.json}`.
Commands route through `flightdeck hub` when running and fall back to local files when offline.
Stay strictly inside the target workspace; never read or mutate unrelated projects.

## Discover before changing

```sh
flightdeck board detect [dir]           # read-only repo, forge, branch, iOS & workflow detection
flightdeck board schema                 # v0.6 enums, gate hooks, bounds, and actor rules
flightdeck board context <ws>           # compact snapshot for one workspace only (no secrets)
flightdeck board export <ws>            # full secret-free snapshot (brief/steps/evidence/decisions/tracks)
flightdeck board overlaps <ws>          # check active branches for shared modified files
```

Use `context <ws>` instead of `list` when working on one project so other workspaces stay out of context.
`context` and `export` omit `machine.json` auth profiles and credentials.

## Configure, bridge & Hybrid 2-Mac sync

```sh
flightdeck board init [preset] [dir] [name]
flightdeck board patch <ws> '<json>|@file' [--dry-run]
flightdeck board columns-set <ws> '<json>|@file' [--dry-run]
flightdeck board sync-gh <ws> [--dry-run]
flightdeck board register-remote <machine> <remote-ws> <remote-root> [local-id]
flightdeck machine set-state-repo <url|--clear>
flightdeck machine set-max-swarms <1..=12>
flightdeck board sync-state [ws]        # opt-in 3-way field merge with private git state_repo + peer poke
flightdeck board demo [--clear]
```

Workflow presets: `simple` (default), `multi-repo-pr`, `multi-repo-mr`, `monorepo-ui`, `shared-trunk`.

- Always run `--dry-run` first when editing project config, columns, or syncing GitHub issues.
- `patch` accepts only: `name`, `group`, `mode_label`, `isolation`, `tracker`, `scopes`, `repos`, `max_attempts` (`1..=10`), `state_repo`, `sync_enabled`, `orchestration_mode`, `coordinator_terminal`, `coordinator_tool`, `autopilot`, `autopilot_tool`, `autopilot_review_tool`, `autopilot_timeout_mins` (`5..=240`), `autopilot_machine`, `autopilot_workers` (`1..=12`), `allow_parallel_scopes`, `autopilot_skip_permissions`, `gh_repo`, `gh_label`, `id_prefix`. Unknown fields, `id` / `profile`, escaping repo paths, and human-only changes as an agent are rejected.
- `columns-set` enforces `2..=12` unique columns (`queue | active | gate | done`), requires at least one `queue` and `done`, validates `approve_to` / `bounce_to`, and supports bounded `gate_hook` (`none | commit-trunk | gh-merge-squash | gh-merge | gh-close-issue`) strictly on `gate` columns.
- `sync-gh` requires both `gh_repo` and a maintainer-applied `gh_label`; it matches strictly by `external_ref` (never pulling cards out of `active`/`gate`/`done`).
- **Unified 2-Mac checkouts & Hybrid sync:** Local and remote checkouts sharing the same git `project_key` merge into one workspace. Hybrid sync is opt-in per workspace (`patch <ws> '{"sync_enabled":true}'` + `machine set-state-repo <private-git-url>`, skipping `Company` and repos without `project_key`): `sync-state` runs 3-way field-level merge + tombstone sync every 20s and after local mutations, rebasing offline ID collisions and poking peers over `hc exec`. Without `state_repo`, `register-remote` bridges mutations over argv-only `hc exec`.

## Task lifecycle, 3-Mode Orchestration & Coordinator

```sh
flightdeck board create <ws> "<title>" [--col <col>] [--id <id>] [--scope a,b] [--body "<text>"]
flightdeck board batch <ws> '<json-array>|@file'
flightdeck board move <ws> <card> <col>
flightdeck board run <ws> <card> [--tool claude|codex|agy] [--machine <name>]
flightdeck board link-terminal <ws> <card> "$HC_TERMINAL_ID" [--track <label>]
flightdeck board report <ws> <card> --verdict pass|fail [--sha <hex>] [--summary "<text>"] \
  [--changed "<1-line>"] [--verified "<1-line>"] [--risk "<1-line>"]
flightdeck board bounce <ws> <card> ["<note>"]
flightdeck board revalidate <ws> <card> [--sha <sha>] [--summary "<text>"] [--evidence '<json>']
flightdeck board mode <ws> observer|coordinator|autopilot [--coordinator <term>|--clear-coordinator]
flightdeck board spawn-coordinator <ws> [--tool claude|codex|agy] [--machine <m>]
flightdeck board ask <ws> <card> "<question>" [--from "$HC_TERMINAL_ID"]
flightdeck board reply <ws> <card> <ask-id> ["<answer>"] [--escalate]
flightdeck board followup <ws> <card> "<feedback>" [--actor human|agent]
flightdeck board inbox <ws>
flightdeck board autopilot <ws> on|off|tick [--dry-run]
flightdeck board approve <ws> <card> [decision=idx...] [--run-hook]
flightdeck board delete <ws> <card> [--actor human|agent]
```

- **3 Orchestration Modes:** `observer` (passive board), `coordinator` (Wake-on-Event lead session: workers call `ask` / `report`, hub wakes `coordinator_terminal` via `hc send` without polling, lead reviews and runs `move`, `followup` into the same worker terminal, or `reply [--escalate]` to surface PO decisions in Bell), and `autopilot` (hands-free dispatch respecting `priority`, `needs`, `max_swarms`, overlaps, `ddl_lock`, `heavy_lock`, `shared-trunk` scopes, and timeout auto-holds).
- `batch` pre-validates `1..=25` cards before writing; `report` refuses held cards (`pass` advances 1 column in `observer`/`autopilot`, or holds for lead review in `coordinator`; `fail` bounces and increments `attempt_epoch`).
- `bounce` keeps worktrees/branches intact, increments `attempt_epoch`, and marks `stale_evidence = true`. At `attempt_epoch >= max_attempts` (default `3`), the circuit breaker auto-holds the card; stop looping and report the blocker. After fixing, run `revalidate` or `report --verdict pass --sha <hex>`.

## Shared-trunk & multi-PC Git ops

```sh
flightdeck board commit-trunk <repo-dir> "<message>" <path1> [path2...]
flightdeck board claim <state-repo> <claim-key> [ttl-secs] [--profile <name>]
flightdeck board release <state-repo> <claim-key> [--profile <name>]
```

- On `shared-trunk` repos, commit only leased paths with `commit-trunk` (temporary index + `flock`).
- Across machines, claim `refs/claims/<key>` with atomic CAS leases before taking ownership and release when finished.

## Guardrails

- **Never self-approve human gates.** Gate columns (`kind: "gate"`) and `--run-hook` gate hooks require human sign-off.
- **Actor enforcement:** Whenever `$HC_TERMINAL_ID` is set, `approve`, `move`, `resume`, `delete`, `patch`, `columns-set`, `mode`, `followup`, and `autopilot` run as `agent`, and `--human` / `--actor human` flags are refused.
- **Human-only operations** (rejected as `agent`): `approve` on `gate` columns, moving out of/past a `gate` into `done`, `resume`, `delete`, `mode`, `autopilot on`, setting `sync_enabled`/`state_repo`/`orchestration_mode`/`coordinator_terminal`/`autopilot_machine`/`autopilot_workers`/`allow_parallel_scopes`/`autopilot_skip_permissions`/`gh_repo`, modifying non-`none` `gate_hook`, raising `max_attempts`, or weakening `gate` columns.
- Never modify `~/.config/flightdeck/machine.json` auth profiles or copy credentials into `.flightdeck/` files.
"#;
