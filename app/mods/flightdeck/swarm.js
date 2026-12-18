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
  Mono,
  alpha,
} from "./theme.js";
import { buildSwarmTopology, filterSwarmRoots, shortToolName } from "./store.js";
import { getFocusState, setFocusContext, focusLabelFor, openBoardCard } from "./bridge.js";
import { LeadNode, WorkerNode, Subtree, RootedTree } from "./graph.js";

const STATUS_LABEL = { blocked: "Needs you", error: "Error", working: "Working", done: "Done", idle: "Idle" };
const SWARM_ROOT_W = 256;

function flattenTopology(roots) {
  const out = [];
  const walk = (nodes, depth, root) => {
    for (const n of nodes ?? []) {
      out.push({ node: n, depth, root });
      walk(n.children, depth + 1, root);
    }
  };
  for (const r of roots ?? []) {
    out.push({ node: r, depth: 0, root: r });
    walk(r.children, 1, r);
  }
  return out;
}

export default class SwarmView {
  init(props, cx) {
    this.machineScope = "all";
    this.useFocusFilter = true;
    this.selectedRoot = null;
    this.selectedSub = null;
    this.selectedNode = null;
    this.hideDoneSubs = false;
    this.displayMode = props?.displayMode === "columns" ? "columns" : "graph";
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

  openCard(ref) {
    if (ref?.wsId && ref?.cardId) openBoardCard(ref.wsId, ref.cardId);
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

  key(e, cx, roots, navList = []) {
    const key = e.keystroke ?? e.key ?? "";
    if (this.displayMode === "graph" && navList.length) {
      const idx = navList.findIndex((x) => x.node.address === this.selectedNode);
      const pick = (i) => {
        const next = navList[Math.min(navList.length - 1, Math.max(0, i))];
        if (next) this.selectedNode = next.node.address;
        cx.notify();
        return true;
      };
      if (key === "j" || key === "down") return pick(idx + 1);
      if (key === "k" || key === "up") return pick(idx - 1);
      const cur = navList[Math.max(0, idx)]?.node;
      if (key === "enter") {
        if (cur) this.focusAgent(cur.address, cur.hasPane);
        return true;
      }
      if (key === "p") {
        if (cur) this.peek(cur.address);
        return true;
      }
      return false;
    }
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
    const topo = buildSwarmTopology(agents() ?? [], terminals() ?? [], spaces() ?? [], machines() ?? [], workspaces, {
      focusCtx: ctx,
      useFocusFilter: this.useFocusFilter,
      machineScope: this.machineScope,
      hideDoneSubs: this.hideDoneSubs,
    });
    const model = { roots: topo.allRoots, spaces: topo.spaces, machines: topo.machines };
    const activeSpace = model.spaces.find((sp) => sp.active);
    const roots = topo.roots;
    const navList = flattenTopology(roots);

    if (roots.length && !roots.some((r) => r.address === this.selectedRoot)) {
      this.selectedRoot = roots[0].address;
      this.selectedSub = null;
    }
    if (navList.length && !navList.some((x) => x.node.address === this.selectedNode)) {
      this.selectedNode = navList[0].node.address;
    }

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
        if (this.key(e, cx, roots, navList)) cx.stop_propagation();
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
            Segmented(
              "swarm-display",
              [
                { id: "graph", label: "Graph", tooltip: "Agents and sub-sessions as a tree" },
                { id: "columns", label: "Columns", tooltip: "Root, sub-session and nested columns" },
              ],
              this.displayMode,
              (id, cx) => {
                this.displayMode = id;
                cx.notify();
              },
              k,
            ),
          )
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
      .child(
        this.displayMode === "graph"
          ? this.renderGraph(roots, navList, topo, k, s)
          : this.renderColumns(roots, statusColor, k, s),
      );
  }

  cardBadge(id, ref, k, s) {
    return h_flex()
      .id(id)
      .flex_none()
      .h(16)
      .px(4)
      .gap(4)
      .items_center()
      .rounded(4)
      .bg(s.field)
      .cursor_pointer()
      .hover((st) => st.bg(k.raised))
      .tooltip(`${ref.cardId} · ${ref.title}\n${ref.wsName} · ${ref.colName}${ref.softMatched ? " · matched by ticket" : ""}\nClick to open in Board`)
      .on_click((_e, cx) => {
        cx.stop_propagation();
        this.openCard(ref);
      })
      .child(Mono(ref.cardId, { size: 10, color: ref.softMatched ? k.dim : k.muted }, k));
  }

  renderGraph(roots, navList, topo, k, s) {
    const sel = this.selectedNode;
    const selected = navList.find((x) => x.node.address === sel) ?? null;

    const renderChild = (n) => {
      const w = {
        address: n.address,
        name: n.title,
        status: n.status,
        working: n.status === "working",
        blocked: n.status === "blocked" || n.status === "error",
        live: true,
        hasPane: Boolean(n.hasPane),
        tool: shortToolName(n.program),
        machine: n.machine,
      };
      return Subtree(
        WorkerNode(
          `sw-n-${n.address}`,
          w,
          {
            selected: sel === n.address,
            onClick: (e, cx) => {
              this.selectedNode = n.address;
              if (e?.click_count > 1) this.focusAgent(n.address, n.hasPane);
              cx.notify();
            },
            onPeek: () => this.peek(n.address),
            onFocus: () => this.focusAgent(n.address, true),
            trailing: n.cardRef ? this.cardBadge(`sw-card-${n.address}`, n.cardRef, k, s) : null,
          },
          k,
          s,
        ),
        n.children,
        renderChild,
        k,
        { stem: 12 },
      );
    };

    const rootTree = (r) => {
      const subWorking = navList.filter((x) => x.root === r && x.depth > 0 && x.node.status === "working").length;
      const statsLine = [
        STATUS_LABEL[r.status] ?? r.status,
        r.subCount ? `${r.subCount} sub` : null,
        subWorking ? `${subWorking} working` : null,
        r.cardRef ? r.cardRef.cardId : null,
      ]
        .filter(Boolean)
        .join(" · ");
      const node = LeadNode(
        `sw-root-${r.address}`,
        {
          address: r.address,
          kind: "agent",
          label: r.leadOf ? `Lead · ${r.leadOf.wsName}` : r.spaceName,
          live: true,
          status: r.status,
          tool: shortToolName(r.program),
          name: r.title,
          machine: r.machine,
        },
        {
          statsLine,
          quiet: true,
          width: SWARM_ROOT_W,
          selected: sel === r.address,
          onClick: (e, cx) => {
            this.selectedNode = r.address;
            this.selectedRoot = r.address;
            if (e?.click_count > 1) this.focusAgent(r.address, true);
            cx.notify();
          },
          onFocus: () => this.focusAgent(r.address, true),
        },
        k,
        s,
      );
      return RootedTree(node, SWARM_ROOT_W, r.children, renderChild, k);
    };

    return h_flex()
      .flex_1()
      .min_h(0)
      .items_stretch()
      .overflow_hidden()
      .child(
        div()
          .id("sw-graph-canvas")
          .flex_1()
          .min_w(0)
          .h_full()
          .min_h(0)
          .overflow_scroll()
          .child(
            v_flex()
              .flex_none()
              .p(16)
              .gap(16)
              .when(!roots.length, (v) =>
                v.child(div().py(24).text_size(TEXT.sm).text_color(k.dim).child("No agents in this focus")),
              )
              .children(roots.map((r) => rootTree(r))),
          ),
      )
      .child(this.renderInspector(selected, topo, k, s));
  }

  renderInspector(entry, topo, k, s) {
    const n = entry?.node ?? null;
    const row = (label, value) =>
      h_flex()
        .flex_none()
        .h(20)
        .gap(8)
        .items_center()
        .child(div().flex_none().w(64).text_size(TEXT.xs).text_color(k.dim).child(label))
        .child(div().flex_1().min_w(0).truncate().text_size(TEXT.xs).text_color(k.muted).child(String(value ?? "")));
    const ref = n?.cardRef ?? null;

    return v_flex()
      .id("sw-inspector")
      .flex_none()
      .w(300)
      .h_full()
      .min_h(0)
      .border_l_1()
      .border_color(s.lineSoft)
      .bg(s.canvas)
      .overflow_y_scrollbar()
      .when(!n, (v) =>
        v.child(div().p(16).text_size(TEXT.sm).text_color(k.dim).child("Select an agent")),
      )
      .when(Boolean(n), (v) =>
        v
          .child(
            v_flex()
              .flex_none()
              .px(16)
              .pt(16)
              .pb(12)
              .gap(6)
              .border_b_1()
              .border_color(s.lineSoft)
              .child(
                h_flex()
                  .gap(6)
                  .items_center()
                  .child(StatusDot(n.status, k, 7))
                  .child(div().text_size(TEXT.xs).text_color(k.muted).child(STATUS_LABEL[n.status] ?? n.status))
                  .child(div().flex_1())
                  .child(Mono(entry.depth === 0 ? "root" : `depth ${entry.depth}`, {}, k)),
              )
              .child(div().text_size(TEXT.lg).font_medium().text_color(k.fg).child(n.title))
              .child(
                h_flex()
                  .gap(6)
                  .pt(4)
                  .child(
                    Button(
                      "sw-insp-focus",
                      {
                        label: "Focus pane",
                        icon: "external",
                        size: "sm",
                        disabled: !n.hasPane,
                        tooltip: n.hasPane ? "Focus this agent's pane (Enter)" : "No pane: sub-session",
                        onClick: () => this.focusAgent(n.address, true),
                      },
                      k,
                    ),
                  )
                  .child(
                    Button(
                      "sw-insp-peek",
                      { label: "Peek", icon: "eye", variant: "ghost", size: "sm", tooltip: "Peek output (p)", onClick: () => this.peek(n.address) },
                      k,
                    ),
                  ),
              ),
          )
          .child(
            v_flex()
              .flex_none()
              .px(16)
              .py(12)
              .gap(2)
              .child(row("Address", n.address))
              .child(row("Program", n.program))
              .when(Boolean(n.spaceName), (c) => c.child(row("Space", n.spaceName)))
              .when(Boolean(n.branch), (c) => c.child(row("Branch", n.branch)))
              .child(row("Machine", n.machine ?? "This Mac"))
              .when((n.children?.length ?? 0) > 0, (c) => c.child(row("Children", n.children.length)))
              .when(Boolean(n.leadOf), (c) => c.child(row("Lead of", n.leadOf?.wsName))),
          )
          .child(
            v_flex()
              .flex_none()
              .px(16)
              .py(12)
              .gap(6)
              .border_t_1()
              .border_color(s.lineSoft)
              .child(div().text_size(TEXT.xs).font_medium().text_color(k.dim).child("Board card"))
              .when(!ref, (c) => c.child(div().text_size(TEXT.xs).text_color(k.dim).child("Not linked to a card")))
              .when(Boolean(ref), (c) =>
                c
                  .child(
                    h_flex()
                      .gap(6)
                      .items_center()
                      .child(Mono(ref.cardId, { color: k.muted }, k))
                      .child(div().text_size(TEXT.xs).text_color(k.dim).child(`${ref.wsName} · ${ref.colName}`))
                      .when(Boolean(ref.softMatched), (h) => h.child(Tag("matched", {}, k))),
                  )
                  .child(div().text_size(TEXT.sm).text_color(k.fg).child(ref.title))
                  .child(
                    Button(
                      "sw-insp-card",
                      { label: "Open in Board", icon: "kanban", variant: "secondary", size: "sm", onClick: () => this.openCard(ref) },
                      k,
                    ),
                  ),
              ),
          ),
      );
  }

  renderColumns(roots, statusColor, k, s) {
    const current = roots.find((r) => r.address === this.selectedRoot) ?? null;
    const depth1 = (current?.children ?? []).filter(
      (n) => !this.hideDoneSubs || (n.status !== "done" && n.status !== "idle"),
    );
    const deeper = depth1.flatMap((d1) => this.flattenDescendants(d1.children, 2, d1.title));
    return h_flex()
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
        );
  }
}
