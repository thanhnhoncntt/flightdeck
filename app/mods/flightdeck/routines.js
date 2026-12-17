// T3-style Durable Routines Dashboard tab:
// Weekly stats, pending `ask` approval gates with inline choice buttons, routine list,
// step checkpoint pipeline (✓ audit -> ⏸ ask -> ○ apply), isolated Git worktree Open/Discard,
// step Markdown output reader, and + New routine template creator.

import { div } from "gpui-kit";
import { h_flex, v_flex, Input, InputState } from "gpui-base";
import { spaces } from "herdr";
import { tokens, TEXT, RADIUS, Icon, StatusDot, Pill, ActionBtn, ageText, timeClock, durText, alpha } from "./theme.js";
import { subscribeRoutines, act, startHubNow } from "./client.js";
import { machineOf } from "./store.js";

const TEMPLATES = [
  { id: "t3-approval", label: "T3 Audit → Ask → Apply", desc: "2-step durable workflow with approval gate & isolated worktree" },
  { id: "daily", label: "Daily Agent", desc: "Single-step scheduled agent prompt" },
  { id: "shell", label: "Shell Check", desc: "Lightweight scheduled shell script" },
];

export default class RoutinesView {
  init(_props, cx) {
    this.data = globalThis.__flightdeckRoutines ?? null;
    this.state = "connecting";
    this.selectedSlug = null;
    this.selectedRunId = null;
    this.expandedSteps = new Set();
    this.outputs = new Map();
    this.busy = null;
    this.toast = null;
    this.creating = false;
    this.template = "t3-approval";
    this.nameInput = InputState.new({ placeholder: "Routine name (e.g. Dep audit & upgrade)" });
    this.cwdInput = InputState.new({ placeholder: "Project folder (default: active space or ~)" });

    this.sub = subscribeRoutines(
      cx,
      (val, cx) => {
        this.data = val;
        if (!this.selectedSlug && val?.routines?.length) {
          this.selectedSlug = val.routines[0].slug;
        }
        cx.notify();
      },
      (st, cx) => {
        this.state = st;
        cx.notify();
      },
    );
  }

  close() {
    this.sub?.stop();
  }

  runAction(label, action, args, cx, after = null) {
    this.busy = label;
    cx.notify();
    cx.spawn(async (cx) => {
      const res = await act(action, args, cx).catch((e) => ({ ok: false, error: String(e) }));
      this.busy = null;
      this.toast = res?.ok ? (res.note ?? `${label}: done`) : (res?.error ?? `${label}: failed`);
      if (res?.ok && after) after(res);
      cx.notify();
    });
  }

  toggleStepDetail(slug, runId, idx, cx) {
    const key = `${slug}:${runId}:${idx}`;
    if (this.expandedSteps.has(key)) {
      this.expandedSteps.delete(key);
      cx.notify();
      return;
    }
    this.expandedSteps.add(key);
    if (!this.outputs.has(key)) {
      this.outputs.set(key, "Loading output…");
      cx.spawn(async (cx) => {
        const res = await act("read_output", { slug, run_id: runId, step_index: idx }, cx).catch((e) => ({ ok: false, error: String(e) }));
        this.outputs.set(key, res?.ok ? res.text : (res?.error ?? "No output recorded."));
        cx.notify();
      });
    }
    cx.notify();
  }

  createRoutine(cx) {
    const name = this.nameInput.value().trim() || "Audit and upgrade";
    const activeSpace = (spaces() ?? []).find((s) => s.active);
    const isRemote = Boolean(activeSpace?.machine || machineOf(activeSpace?.id));
    const activeFolder = (!isRemote && activeSpace?.folder) || "~";
    const cwd = this.cwdInput.value().trim() || activeFolder;
    this.runAction("Create routine", "create_template", { template: this.template, name, cwd }, cx, (res) => {
      this.creating = false;
      if (res.slug) this.selectedSlug = res.slug;
    });
  }

  render(cx) {
    const k = tokens();
    const d = this.data;
    const routines = d?.routines ?? [];
    const pendingAsks = d?.pending_asks ?? [];
    const tiles = d?.tiles ?? { total: 0, ok: 0, failed: 0, waiting: 0, unread: 0, cost_usd: 0 };

    if (routines.length && !routines.some((r) => r.slug === this.selectedSlug)) {
      this.selectedSlug = routines[0].slug;
    }
    const current = routines.find((r) => r.slug === this.selectedSlug) ?? null;
    const runs = current?.runs ?? [];
    if (runs.length && !runs.some((x) => x.id === this.selectedRunId)) {
      this.selectedRunId = runs[0].id;
      this.expandedSteps.clear();
    }
    const activeRun = runs.find((x) => x.id === this.selectedRunId) ?? null;

    const tile = (label, value, tone = null) =>
      v_flex()
        .flex_1()
        .p(10)
        .gap(2)
        .rounded(RADIUS.md)
        .border_1()
        .border_color(k.border)
        .bg(k.surface)
        .child(div().text_size(TEXT.xs).text_color(k.dim).child(label))
        .child(div().text_size(TEXT.lg).font_bold().text_color(tone ?? k.fg).child(String(value)));

    return v_flex()
      .id("fd-routines")
      .size_full()
      .overflow_hidden()
      .bg(k.bg)
      .text_color(k.fg)
      // Header
      .child(
        h_flex()
          .flex_none()
          .px(20)
          .py(14)
          .gap(12)
          .items_center()
          .border_b_1()
          .border_color(k.border)
          .child(Icon("clock", { size: 18, color: k.fg }))
          .child(
            v_flex()
              .flex_1()
              .min_w(0)
              .gap(2)
              .child(div().text_size(TEXT.lg).font_semibold().child("Routines"))
              .child(div().text_size(TEXT.xs).text_color(k.muted).child(d?.routines_dir ? `Durable multi-step schedules, auto-worktree & hot-reload · ${d.routines_dir}` : "Connecting to Flightdeck hub…")),
          )
          .when(this.state.startsWith("error"), (e) =>
            e.child(
              ActionBtn(
                "rt-start-hub",
                {
                  label: "Start hub",
                  icon: "play",
                  tone: k.warning,
                  onClick: (_e, cx) => {
                    cx.spawn(async (cx) => {
                      await startHubNow().catch(() => {});
                      cx.notify();
                    });
                  },
                },
                k,
              ),
            ),
          )
          .child(
            ActionBtn(
              "rt-new-toggle",
              {
                label: this.creating ? "Close form" : "New routine",
                icon: this.creating ? "x" : "plus",
                primary: !this.creating,
                onClick: (_e, cx) => ((this.creating = !this.creating), cx.notify()),
              },
              k,
            ),
          ),
      )
      // Hub error or toast bar
      .when(this.state.startsWith("error") || Boolean(this.toast), (e) =>
        e.child(
          h_flex()
            .flex_none()
            .px(20)
            .py(8)
            .bg(this.state.startsWith("error") ? alpha(k.error, 0.14) : alpha(k.info, 0.14))
            .border_b_1()
            .border_color(k.border)
            .text_size(TEXT.xs)
            .child(div().flex_1().child(this.toast || this.state))
            .when(Boolean(this.toast), (h) => h.child(div().id("rt-toast-close").cursor_pointer().text_color(k.muted).on_click((_e, cx) => ((this.toast = null), cx.notify())).child("✕"))),
        ),
      )
      // Inline New Routine form
      .when(this.creating, (e) => e.child(this.renderNewForm(k, cx)))
      // Pending T3 Approval Banner
      .when(pendingAsks.length > 0, (e) =>
        e.child(
          v_flex()
            .flex_none()
            .px(20)
            .pt(12)
            .gap(8)
            .children(
              pendingAsks.map((p) =>
                v_flex()
                  .id(`rt-ask-${p.slug}-${p.run_id}`)
                  .p(12)
                  .gap(8)
                  .rounded(RADIUS.lg)
                  .border_1()
                  .border_color(alpha(k.error, 0.55))
                  .bg(alpha(k.error, 0.1))
                  .child(
                    h_flex()
                      .gap(8)
                      .items_center()
                      .child(StatusDot("waiting_approval", k, 9))
                      .child(div().flex_1().text_size(TEXT.base).font_semibold().child(`${p.routine_name} — ${p.ask.title}`))
                      .child(div().text_size(TEXT.xs).text_color(k.muted).child(ageText(p.ask.asked_at))),
                  )
                  .when(Boolean(p.ask.summary), (v) => v.child(div().text_size(TEXT.sm).text_color(k.muted).child(p.ask.summary)))
                  .child(
                    h_flex()
                      .gap(6)
                      .flex_wrap()
                      .children(
                        (p.ask.choices ?? []).map((choice, idx) =>
                          ActionBtn(
                            `rt-ask-btn-${p.run_id}-${idx}`,
                            {
                              label: choice,
                              primary: idx === 0,
                              tone: idx === 0 ? k.success : null,
                              onClick: (_e, cx) => this.runAction(choice, "answer", { slug: p.slug, run_id: p.run_id, choice }, cx),
                            },
                            k,
                          ),
                        ),
                      )
                      .when(Boolean(p.worktree_path), (h) =>
                        h.child(ActionBtn(`rt-ask-wt-${p.run_id}`, { label: "Open worktree", icon: "git-branch", onClick: (_e, cx) => this.runAction("Open worktree", "open_worktree", { slug: p.slug, run_id: p.run_id }, cx) }, k)),
                      ),
                  ),
              ),
            ),
        ),
      )
      // Weekly Tiles
      .child(
        h_flex()
          .flex_none()
          .items_stretch()
          .px(20)
          .pt(12)
          .gap(10)
          .child(tile("Routines", tiles.total))
          .child(tile("Ok (7d)", tiles.ok, tiles.ok > 0 ? k.success : null))
          .child(tile("Awaiting ask", tiles.waiting, tiles.waiting > 0 ? k.error : null))
          .child(tile("Failed (7d)", tiles.failed, tiles.failed > 0 ? k.error : null))
          .child(tile("Est. spend (7d)", `$${Number(tiles.cost_usd ?? 0).toFixed(2)}`)),
      )
      // Master-detail split (items_stretch + h_full keeps both panes top-aligned and independently scrollable in GPUI)
      .child(
        h_flex()
          .flex_1()
          .min_h(0)
          .items_stretch()
          .overflow_hidden()
          .p(20)
          .gap(16)
          // Left: Routine list
          .child(
            v_flex()
              .id("rt-list")
              .w(320)
              .flex_none()
              .h_full()
              .min_h(0)
              .gap(8)
              .overflow_y_scrollbar()
              .when(!routines.length, (v) =>
                v.child(
                  v_flex()
                    .flex_none()
                    .p(16)
                    .gap(8)
                    .rounded(RADIUS.lg)
                    .border_1()
                    .border_color(k.border)
                    .bg(k.surface)
                    .child(div().text_size(TEXT.base).font_semibold().child("No routines yet"))
                    .child(div().text_size(TEXT.xs).text_color(k.muted).child("Click New routine above to create a T3-style Audit → Ask → Apply workflow or scheduled task.")),
                ),
              )
              .children(
                routines.map((r) => {
                  const sel = r.slug === this.selectedSlug;
                  const nextTs = r.next_runs?.[0];
                  return v_flex()
                    .id(`rt-row-${r.slug}`)
                    .flex_none()
                    .p(12)
                    .gap(6)
                    .rounded(RADIUS.lg)
                    .border_1()
                    .border_color(sel ? k.primary : k.border)
                    .bg(sel ? k.selected : k.surface)
                    .cursor_pointer()
                    .on_click((_e, cx) => {
                      this.selectedSlug = r.slug;
                      this.selectedRunId = r.runs?.[0]?.id ?? null;
                      this.expandedSteps.clear();
                      cx.notify();
                    })
                    .child(
                      h_flex()
                        .gap(8)
                        .items_center()
                        .child(StatusDot(r.state, k, 9))
                        .child(div().flex_1().min_w(0).truncate().text_size(TEXT.base).font_semibold().child(r.name))
                        .when(r.worktree, (e) => e.child(Icon("git-branch", { size: 12, color: k.info }))),
                    )
                    .child(
                      h_flex()
                        .gap(6)
                        .items_center()
                        .text_size(TEXT.xs)
                        .text_color(k.muted)
                        .child(div().child(r.when || "manual"))
                        .when(Boolean(nextTs), (e) => e.child(div().text_color(k.dim).child(`· next ${timeClock(nextTs)}`)))
                        .child(div().flex_1())
                        .child(div().text_color(k.dim).child(`${r.steps_def?.length ?? 1} step${(r.steps_def?.length ?? 1) > 1 ? "s" : ""}`)),
                    );
                }),
              ),
          )
          // Right: Selected Routine + Turn Checkpoints + On-Demand Output
          .child(
            v_flex()
              .id("rt-detail")
              .flex_1()
              .min_w(0)
              .h_full()
              .min_h(0)
              .p(16)
              .gap(12)
              .rounded(RADIUS.lg)
              .border_1()
              .border_color(k.border)
              .bg(k.surface)
              .overflow_y_scrollbar()
              .when(!current, (v) => v.child(div().text_size(TEXT.sm).text_color(k.dim).child("Select a routine to inspect its steps, checkpoints, and runs.")))
              .when(Boolean(current), (v) => this.renderDetail(v, current, activeRun, k, cx)),
          ),
      );
  }

  renderNewForm(k, cx) {
    return v_flex()
      .flex_none()
      .mx(20)
      .mt(12)
      .p(14)
      .gap(10)
      .rounded(RADIUS.lg)
      .border_1()
      .border_color(k.primary)
      .bg(k.surface)
      .child(div().text_size(TEXT.sm).font_semibold().child("Create a new routine"))
      .child(
        h_flex()
          .gap(6)
          .flex_wrap()
          .children(
            TEMPLATES.map((t) =>
              Pill(`tpl-${t.id}`, t.label, { active: this.template === t.id, tooltip: t.desc, onClick: (_e, cx) => ((this.template = t.id), cx.notify()) }, k),
            ),
          ),
      )
      .child(
        h_flex()
          .gap(8)
          .child(h_flex().flex_1().h(32).px(10).items_center().rounded(RADIUS.md).border_1().border_color(k.input).bg(k.bg).child(Input.new(this.nameInput).flex_1().h_full().text_size(TEXT.sm).text_color(k.fg)))
          .child(h_flex().flex_1().h(32).px(10).items_center().rounded(RADIUS.md).border_1().border_color(k.input).bg(k.bg).child(Input.new(this.cwdInput).flex_1().h_full().text_size(TEXT.sm).text_color(k.fg)))
          .child(ActionBtn("tpl-create-go", { label: "Create", icon: "check", primary: true, onClick: (_e, cx) => this.createRoutine(cx) }, k)),
      );
  }

  renderDetail(v, r, activeRun, k, cx) {
    const isRunning = activeRun && (activeRun.status === "running" || activeRun.status === "waiting_approval");
    const wtLabel = r.worktree_mode === "always" ? "worktree: always" : r.worktree_mode === "auto" ? "worktree: auto (git)" : null;
    return v
      // Routine header + actions
      .child(
        h_flex()
          .flex_none()
          .gap(8)
          .items_center()
          .child(
            v_flex()
              .flex_1()
              .min_w(0)
              .gap(2)
              .child(
                h_flex()
                  .gap(8)
                  .items_center()
                  .child(div().text_size(TEXT.lg).font_semibold().child(r.name))
                  .when(Boolean(wtLabel), (h) =>
                    h.child(
                      h_flex()
                        .gap(4)
                        .px(6)
                        .py(2)
                        .rounded(4)
                        .bg(alpha(k.info, 0.14))
                        .items_center()
                        .child(Icon("git-branch", { size: 11, color: k.info }))
                        .child(div().text_size(TEXT.xs).text_color(k.info).child(wtLabel)),
                    ),
                  ),
              )
              .child(div().truncate().text_size(TEXT.xs).text_color(k.muted).child(`${r.path} · cwd: ${r.cwd}`)),
          )
          .child(ActionBtn("dt-run", { label: "Run now", icon: "play", primary: true, onClick: (_e, cx) => this.runAction("Run", "run", { slug: r.slug }, cx) }, k))
          .when(Boolean(isRunning), (e) =>
            e.child(ActionBtn("dt-stop", { label: "Stop", icon: "circle-stop", tone: k.error, onClick: (_e, cx) => this.runAction("Stop", "stop", { slug: r.slug, run_id: activeRun.id }, cx) }, k)),
          )
          .child(ActionBtn("dt-pause", { label: r.paused ? "Resume" : "Pause", icon: r.paused ? "play" : "circle-pause", onClick: (_e, cx) => this.runAction(r.paused ? "Resume" : "Pause", "pause", { slug: r.slug, paused: !r.paused }, cx) }, k))
          .child(ActionBtn("dt-del", { icon: "trash", size: "icon", tone: k.error, tooltip: "Delete routine", onClick: (_e, cx) => this.runAction("Delete", "delete", { slug: r.slug }, cx) }, k)),
      )
      // Run history selector pills
      .when((r.runs ?? []).length > 0, (e) =>
        e.child(
          h_flex()
            .flex_none()
            .gap(6)
            .flex_wrap()
            .items_center()
            .child(div().text_size(TEXT.xs).text_color(k.dim).child("Runs:"))
            .children(
              (r.runs ?? []).slice(0, 8).map((run) =>
                Pill(
                  `run-pill-${run.id}`,
                  `${run.status} · ${ageText(run.started_at)}`,
                  {
                    active: activeRun?.id === run.id,
                    color: run.status === "failed" || run.status === "waiting_approval" ? k.error : run.status === "ok" ? k.success : null,
                    onClick: (_e, cx) => {
                      this.selectedRunId = run.id;
                      this.expandedSteps.clear();
                      cx.notify();
                    },
                  },
                  k,
                ),
              ),
            ),
        ),
      )
      // Turn / Step Checkpoints (T3 Code inspired: compact 1-line summaries + on-demand expandable detail)
      .when(Boolean(activeRun), (e) =>
        e.child(
          v_flex()
            .flex_none()
            .p(12)
            .gap(8)
            .rounded(RADIUS.md)
            .border_1()
            .border_color(k.border)
            .bg(k.bg)
            .child(
              h_flex()
                .gap(8)
                .items_center()
                .child(div().flex_1().text_size(TEXT.sm).font_semibold().child("Turn Checkpoints"))
                .when(Boolean(activeRun.worktree_branch), (h) =>
                  h.child(div().px(6).py(1).rounded(4).bg(k.raised).text_size(TEXT.xs).text_color(k.info).child(activeRun.worktree_branch)),
                )
                .when(Boolean(activeRun.worktree_path), (h) =>
                  h
                    .child(ActionBtn("wt-open", { label: "Open worktree", icon: "git-branch", size: "xs", onClick: (_e, cx) => this.runAction("Open worktree", "open_worktree", { slug: r.slug, run_id: activeRun.id }, cx) }, k))
                    .child(ActionBtn("wt-discard", { label: "Discard", icon: "trash", size: "xs", tone: k.error, onClick: (_e, cx) => this.runAction("Discard worktree", "discard_worktree", { slug: r.slug, run_id: activeRun.id }, cx) }, k)),
                ),
            )
            .when(Boolean(activeRun.outcome_note), (v2) => v2.child(div().text_size(TEXT.xs).text_color(k.muted).child(activeRun.outcome_note)))
            .children(
              (activeRun.steps ?? []).map((st, idx) => {
                const key = `${r.slug}:${activeRun.id}:${idx}`;
                const expanded = this.expandedSteps.has(key);
                const hasDetail = Boolean(st.output_path);
                const tag = st.kind === "ask" ? "ask" : st.agent ? `${st.agent}${st.model ? `/${st.model}` : ""}` : st.kind;
                const dur = st.started_at ? durText(st.started_at, st.finished_at) : "";
                const summary =
                  st.summary ||
                  (st.status === "waiting"
                    ? "Waiting for your approval"
                    : st.status === "running"
                      ? "Running…"
                      : st.status === "skipped"
                        ? "Skipped"
                        : st.status === "pending"
                          ? "Pending"
                          : "Completed");
                return v_flex()
                  .id(`cp-${activeRun.id}-${idx}`)
                  .flex_none()
                  .p(10)
                  .gap(6)
                  .rounded(RADIUS.md)
                  .border_1()
                  .border_color(expanded ? k.primary : k.border)
                  .bg(k.surface)
                  .child(
                    h_flex()
                      .gap(8)
                      .items_center()
                      .child(StatusDot(st.status, k, 8))
                      .child(div().text_size(TEXT.sm).font_semibold().child(`${idx + 1}. ${st.name}`))
                      .child(div().px(5).py(1).rounded(4).bg(k.raised).text_size(TEXT.xs).text_color(k.muted).child(tag))
                      .when(Boolean(dur), (h) => h.child(div().text_size(TEXT.xs).text_color(k.dim).child(dur)))
                      .child(div().flex_1())
                      .when(hasDetail, (h) =>
                        h.child(
                          ActionBtn(
                            `cp-toggle-${activeRun.id}-${idx}`,
                            {
                              label: expanded ? "Hide detail" : "Details",
                              icon: expanded ? "chevron-down" : "chevron-right",
                              size: "xs",
                              onClick: (_e, cx) => this.toggleStepDetail(r.slug, activeRun.id, idx, cx),
                            },
                            k,
                          ),
                        ),
                      ),
                  )
                  .child(div().truncate().text_size(TEXT.xs).text_color(st.status === "failed" ? k.error : k.muted).child(summary))
                  .when(expanded, (v2) =>
                    v2.child(
                      v_flex()
                        .p(10)
                        .gap(4)
                        .rounded(RADIUS.sm)
                        .border_1()
                        .border_color(alpha(k.border, 0.8))
                        .bg(k.chrome)
                        .child(div().text_size(TEXT.sm).whitespace_normal().text_color(k.fg).child(String(this.outputs.get(key) ?? "").slice(0, 6000))),
                    ),
                  );
              }),
            ),
        ),
      )
      // Routine Markdown source preview when no runs yet
      .when(!activeRun, (v2) =>
        v2.child(
          v_flex()
            .flex_none()
            .p(12)
            .gap(6)
            .rounded(RADIUS.md)
            .border_1()
            .border_color(k.border)
            .bg(k.chrome)
            .child(div().text_size(TEXT.xs).font_semibold().text_color(k.muted).child("Routine definition (.md) — edits hot-reload automatically"))
            .child(div().text_size(TEXT.xs).whitespace_normal().text_color(k.muted).child(r.raw || "")),
        ),
      );
  }
}
