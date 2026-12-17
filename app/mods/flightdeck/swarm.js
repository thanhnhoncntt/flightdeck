import { div } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { agents, terminals, spaces, machines, run } from "herdr";
import {
  tokens,
  surfaces,
  TEXT,
  Icon,
  Dot,
  StatusDot,
  Button,
  Tag,
  Segmented,
} from "./theme.js";
import { buildSwarmModel, filterSwarmRoots } from "./store.js";
import { getFocusState, setFocusContext, focusLabelFor } from "./bridge.js";

const STATUS_LABEL = { blocked: "Needs you", error: "Error", working: "Working", done: "Done", idle: "Idle" };

export default class SwarmView {
  init(_props, cx) {
    this.machineScope = "all";
    this.useFocusFilter = true;
    this.selectedRoot = null;
    this.selectedSub = null;
    this.hideDoneSubs = false;
    this.focus = cx.focus_handle();
  }

  focusAgent(addr, hasPane) {
    if (!addr) return;
    if (hasPane) run("agent.focus", { terminal: addr });
    else run("terminal.peek", { terminal: addr });
  }

  peek(addr) {
    if (addr) run("terminal.peek", { terminal: addr });
  }

  flattenDescendants(nodes, depth = 1, parentTitle = "") {
    const out = [];
    for (const n of nodes ?? []) {
      if (this.hideDoneSubs && (n.status === "done" || n.status === "idle")) continue;
      out.push({ node: n, depth, parentTitle });
      out.push(...this.flattenDescendants(n.children, depth + 1, n.title));
    }
    return out;
  }

  key(e, cx, roots) {
    const key = e.keystroke ?? e.key ?? "";
    const idx = roots.findIndex((r) => r.address === this.selectedRoot);
    if (key === "j" || key === "down") {
      const next = roots[Math.min(roots.length - 1, Math.max(0, idx + 1))];
      if (next) this.selectedRoot = next.address;
      cx.notify();
      return true;
    }
    if (key === "k" || key === "up") {
      const prev = roots[Math.max(0, idx - 1)];
      if (prev) this.selectedRoot = prev.address;
      cx.notify();
      return true;
    }
    if (key === "enter") {
      const active = roots.find((r) => r.address === this.selectedRoot);
      if (active) this.focusAgent(active.address, true);
      return true;
    }
    if (key === "p") {
      const target = this.selectedSub ?? this.selectedRoot;
      if (target) this.peek(target);
      return true;
    }
    return false;
  }

  render(cx) {
    const k = tokens();
    const s = surfaces(k);
    const workspaces = globalThis.__flightdeckBoard?.workspaces ?? [];
    const { ctx } = getFocusState();
    const model = buildSwarmModel(agents() ?? [], terminals() ?? [], spaces() ?? [], machines() ?? []);
    const activeSpace = model.spaces.find((sp) => sp.active);

    const ctxFiltered =
      this.useFocusFilter && ctx.kind !== "all"
        ? filterSwarmRoots(model.roots, "focus", workspaces, ctx)
        : model.roots;
    const roots = filterSwarmRoots(ctxFiltered, this.machineScope);

    if (roots.length && !roots.some((r) => r.address === this.selectedRoot)) {
      this.selectedRoot = roots[0].address;
      this.selectedSub = null;
    }
    const current = roots.find((r) => r.address === this.selectedRoot) ?? null;
    const depth1 = (current?.children ?? []).filter(
      (n) => !this.hideDoneSubs || (n.status !== "done" && n.status !== "idle"),
    );
    const deeper = depth1.flatMap((d1) => this.flattenDescendants(d1.children, 2, d1.title));

    const focusLabel = focusLabelFor(ctx, workspaces);
    const focusSegActive = !this.useFocusFilter
      ? "all"
      : ctx.kind === "group"
        ? `group:${ctx.group}`
        : ctx.kind === "ws"
          ? "focus"
          : "all";

    const focusItems = [
      { id: "all", label: "All spaces", count: model.roots.length },
      {
        id: "group:Company",
        label: "Company",
        dot: s.company,
        count: filterSwarmRoots(model.roots, "group:Company", workspaces).length,
      },
      {
        id: "group:Personal",
        label: "Personal",
        dot: s.personal,
        count: filterSwarmRoots(model.roots, "group:Personal", workspaces).length,
      },
      ...(ctx.kind === "ws"
        ? [{ id: "focus", label: focusLabel, count: filterSwarmRoots(model.roots, "focus", workspaces, ctx).length }]
        : []),
    ];

    const scopeItems = [
      { id: "all", label: "All machines" },
      ...(activeSpace ? [{ id: `space:${activeSpace.id}`, label: `This space (${activeSpace.name})` }] : []),
      { id: "machine:local", label: "Local" },
      ...model.machines.map((m) => ({ id: `machine:${m}`, label: m })),
    ];

    const statusColor = (st) =>
      st === "blocked" || st === "error" ? k.error : st === "working" ? k.working : st === "done" ? k.success : k.dim;

    return v_flex()
      .id("fd-swarm")
      .track_focus(this.focus)
      .size_full()
      .overflow_hidden()
      .bg(s.canvas)
      .text_color(k.fg)
      .on_mouse_down("left", () => this.focus.focus())
      .on_key_down((e, cx) => {
        if (this.key(e, cx, roots)) cx.stop_propagation();
      })
      .child(
        h_flex()
          .flex_none()
          .h(48)
          .px(16)
          .gap(10)
          .items_center()
          .border_b_1()
          .border_color(s.line)
          .bg(s.canvas)
          .child(
            Segmented(
              "swarm-ctx-seg",
              focusItems,
              focusSegActive,
              (id, cx) => {
                if (id === "all") {
                  this.useFocusFilter = false;
                  setFocusContext({ kind: "all" }, { followHerdr: false });
                } else if (id.startsWith("group:")) {
                  this.useFocusFilter = true;
                  setFocusContext({ kind: "group", group: id.slice(6) }, { followHerdr: false });
                } else {
                  this.useFocusFilter = true;
                }
                cx.notify();
              },
              k,
            ),
          )
          .when(scopeItems.length > 1, (h) =>
            h.child(
              Segmented(
                "swarm-mach-seg",
                scopeItems,
                this.machineScope,
                (id, cx) => {
                  this.machineScope = id;
                  cx.notify();
                },
                k,
              ),
            ),
          )
          .child(div().flex_1())
          .child(
            Button(
              "swarm-hide-done",
              {
                label: this.hideDoneSubs ? "Active subs only" : "Hide done subs",
                variant: this.hideDoneSubs ? "secondary" : "ghost",
                size: "sm",
                onClick: (_e, cx) => {
                  this.hideDoneSubs = !this.hideDoneSubs;
                  cx.notify();
                },
              },
              k,
            ),
          ),
      )
      // h_flex defaults to items_center in GPUI; items_stretch + h_full keeps columns top-aligned and independently scrollable.
      .child(
        h_flex()
          .flex_1()
          .min_h(0)
          .items_stretch()
          .overflow_hidden()
          .p(16)
          .gap(12)
          .child(
            v_flex()
              .flex_1()
              .min_w(220)
              .h_full()
              .min_h(0)
              .rounded(10)
              .bg(s.lane)
              .overflow_hidden()
              .child(
                h_flex()
                  .flex_none()
                  .h(38)
                  .px(12)
                  .gap(8)
                  .items_center()
                  .child(Dot(k.working, 6))
                  .child(div().text_size(TEXT.sm).font_semibold().text_color(k.muted).child("Root agents"))
                  .child(div().text_size(TEXT.xs).text_color(k.dim).child(String(roots.length))),
              )
              .child(
                v_flex()
                  .id("swarm-col-0")
                  .flex_1()
                  .w_full()
                  .min_h(0)
                  .px(8)
                  .pb(8)
                  .gap(8)
                  .overflow_y_scrollbar()
                  .when(!roots.length, (v) =>
                    v.child(
                      div()
                        .flex_none()
                        .py(24)
                        .px(12)
                        .text_center()
                        .text_size(TEXT.xs)
                        .text_color(k.dim)
                        .child("No agents in this focus"),
                    ),
                  )
                  .children(
                    roots.map((r) => {
                      const sel = r.address === this.selectedRoot;
                      return v_flex()
                        .id(`swarm-root-${r.address}`)
                        .flex_none()
                        .p(12)
                        .gap(6)
                        .rounded(8)
                        .bg(sel ? s.cardSel : s.card)
                        .border_1()
                        .border_color(sel ? s.focus : s.cardLine)
                        .cursor_pointer()
                        .hover((st) => st.bg(sel ? s.cardSel : s.cardHover).border_color(sel ? s.focus : s.cardLineHover))
                        .on_click((e, cx) => {
                          this.selectedRoot = r.address;
                          this.selectedSub = null;
                          if (e.click_count > 1) this.focusAgent(r.address, true);
                          cx.notify();
                        })
                        .child(
                          h_flex()
                            .gap(8)
                            .items_center()
                            .child(StatusDot(r.status, k, 7))
                            .child(div().flex_1().min_w(0).truncate().text_size(TEXT.base).font_medium().child(r.title))
                            .when(r.subCount > 0, (e) => e.child(Tag(`${r.subCount} sub`, {}, k))),
                        )
                        .child(
                          h_flex()
                            .gap(6)
                            .items_center()
                            .text_size(TEXT.xs)
                            .child(div().text_color(k.muted).child(r.spaceName))
                            .when(Boolean(r.machine), (e) => e.child(Tag(r.machine, { tone: "teal" }, k)))
                            .child(div().flex_1())
                            .child(div().text_color(statusColor(r.status)).child(STATUS_LABEL[r.status] ?? r.status)),
                        )
                        .child(
                          h_flex()
                            .gap(6)
                            .pt(2)
                            .items_center()
                            .child(
                              Button(
                                `swarm-go-${r.address}`,
                                {
                                  label: "Focus",
                                  icon: "external",
                                  variant: "secondary",
                                  size: "sm",
                                  onClick: (_e, cx) => {
                                    cx.stop_propagation();
                                    this.focusAgent(r.address, true);
                                  },
                                },
                                k,
                              ),
                            )
                            .child(div().flex_1())
                            .child(div().text_size(TEXT.xs).text_color(k.dim).child(r.address)),
                        );
                    }),
                  ),
              ),
          )
          .child(
            v_flex()
              .flex_1()
              .min_w(220)
              .h_full()
              .min_h(0)
              .rounded(10)
              .bg(s.lane)
              .overflow_hidden()
              .child(
                h_flex()
                  .flex_none()
                  .h(38)
                  .px(12)
                  .gap(8)
                  .items_center()
                  .child(Dot(k.done, 6))
                  .child(div().text_size(TEXT.sm).font_semibold().text_color(k.muted).child("Sub-sessions"))
                  .child(div().text_size(TEXT.xs).text_color(k.dim).child(String(depth1.length))),
              )
              .child(
                v_flex()
                  .id("swarm-col-1")
                  .flex_1()
                  .w_full()
                  .min_h(0)
                  .px(8)
                  .pb(8)
                  .gap(8)
                  .overflow_y_scrollbar()
                  .when(!depth1.length, (v) =>
                    v.child(
                      div()
                        .flex_none()
                        .py(24)
                        .px(12)
                        .text_center()
                        .text_size(TEXT.xs)
                        .text_color(k.dim)
                        .child(current ? "No live sub-sessions" : "Select a root agent"),
                    ),
                  )
                  .children(
                    depth1.map((sub) => {
                      const sel = sub.address === this.selectedSub;
                      return v_flex()
                        .id(`swarm-sub-${sub.address}`)
                        .flex_none()
                        .p(12)
                        .gap(6)
                        .rounded(8)
                        .bg(sel ? s.cardSel : s.card)
                        .border_1()
                        .border_color(sel ? s.focus : s.cardLine)
                        .cursor_pointer()
                        .hover((st) => st.bg(sel ? s.cardSel : s.cardHover).border_color(sel ? s.focus : s.cardLineHover))
                        .on_click((_e, cx) => {
                          this.selectedSub = sub.address;
                          cx.notify();
                        })
                        .child(
                          h_flex()
                            .gap(8)
                            .items_center()
                            .child(StatusDot(sub.status, k, 7))
                            .child(div().flex_1().min_w(0).truncate().text_size(TEXT.base).font_medium().child(sub.title))
                            .when(sub.children.length > 0, (e) => e.child(Tag(`+${sub.children.length}`, { tone: "blue" }, k))),
                        )
                        .child(
                          h_flex()
                            .gap(6)
                            .items_center()
                            .text_size(TEXT.xs)
                            .child(div().text_color(statusColor(sub.status)).child(STATUS_LABEL[sub.status] ?? sub.status))
                            .when(Boolean(sub.machine), (e) => e.child(div().text_color(k.info).child(sub.machine)))
                            .child(div().flex_1())
                            .child(div().text_color(k.dim).child(sub.address)),
                        )
                        .child(
                          h_flex()
                            .gap(6)
                            .pt(2)
                            .child(
                              Button(
                                `swarm-peek-${sub.address}`,
                                {
                                  label: "Peek",
                                  icon: "eye",
                                  variant: "secondary",
                                  size: "sm",
                                  onClick: (_e, cx) => {
                                    cx.stop_propagation();
                                    this.peek(sub.address);
                                  },
                                },
                                k,
                              ),
                            )
                            .when(sub.hasPane, (e) =>
                              e.child(
                                Button(
                                  `swarm-focus-${sub.address}`,
                                  {
                                    label: "Focus",
                                    icon: "external",
                                    variant: "ghost",
                                    size: "sm",
                                    onClick: (_e, cx) => {
                                      cx.stop_propagation();
                                      this.focusAgent(sub.address, true);
                                    },
                                  },
                                  k,
                                ),
                              ),
                            ),
                        );
                    }),
                  ),
              ),
          )
          .child(
            v_flex()
              .flex_1()
              .min_w(220)
              .h_full()
              .min_h(0)
              .rounded(10)
              .bg(s.lane)
              .overflow_hidden()
              .child(
                h_flex()
                  .flex_none()
                  .h(38)
                  .px(12)
                  .gap(8)
                  .items_center()
                  .child(Dot(k.dim, 6))
                  .child(div().text_size(TEXT.sm).font_semibold().text_color(k.muted).child("Nested & details"))
                  .child(div().text_size(TEXT.xs).text_color(k.dim).child(String(deeper.length))),
              )
              .child(
                v_flex()
                  .id("swarm-col-2")
                  .flex_1()
                  .w_full()
                  .min_h(0)
                  .px(8)
                  .pb(8)
                  .gap(8)
                  .overflow_y_scrollbar()
                  .children(
                    deeper.map(({ node, depth, parentTitle }) =>
                      v_flex()
                        .id(`swarm-deep-${node.address}`)
                        .flex_none()
                        .p(10)
                        .gap(4)
                        .rounded(8)
                        .bg(s.card)
                        .border_1()
                        .border_color(s.cardLine)
                        .child(div().text_size(TEXT.xs).text_color(k.dim).child(`Depth ${depth} · under ${parentTitle}`))
                        .child(
                          h_flex()
                            .gap(8)
                            .items_center()
                            .child(StatusDot(node.status, k, 7))
                            .child(div().flex_1().min_w(0).truncate().text_size(TEXT.sm).font_medium().child(node.title))
                            .child(
                              Button(
                                `swarm-dpeek-${node.address}`,
                                { label: "Peek", icon: "eye", variant: "secondary", size: "sm", onClick: () => this.peek(node.address) },
                                k,
                              ),
                            ),
                        ),
                    ),
                  )
                  .when(Boolean(current), (v) =>
                    v.child(
                      v_flex()
                        .flex_none()
                        .p(12)
                        .gap(6)
                        .rounded(8)
                        .bg(s.card)
                        .border_1()
                        .border_color(s.cardLine)
                        .child(div().text_size(TEXT.sm).font_semibold().text_color(k.fg).child("Selected root"))
                        .child(div().text_size(TEXT.xs).text_color(k.muted).child(`Address · ${current.address}`))
                        .child(
                          div()
                            .text_size(TEXT.xs)
                            .text_color(k.muted)
                            .child(`Space · ${current.spaceName}${current.branch ? ` · ${current.branch}` : ""}`),
                        )
                        .child(div().text_size(TEXT.xs).text_color(k.muted).child(`Machine · ${current.machine ?? "This computer"}`))
                        .child(div().text_size(TEXT.xs).text_color(k.muted).child(`Program · ${current.program}`)),
                    ),
                  ),
              ),
          ),
      );
  }
}
