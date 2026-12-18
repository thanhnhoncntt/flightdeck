import { div } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { TEXT, Icon, StatusDot, Mono, Chip, Button, Tag, alpha, monoFont } from "./theme.js";

// Orthogonal node-graph primitives. Connectors are pure flexbox: every row owns a stretched gutter whose
// top/bottom halves draw the trunk, so spines start and end exactly at the first/last child midpoint
// whatever the node heights are. No measured pixels, no absolute positioning.

export const GRAPH = {
  leadW: 220,
  cardW: 248,
  workerW: 210,
  gutter: 24,
  stem: 20,
  edge: 64,
  rowPad: 4,
};

const NODE_BG = { lead: "#1f1f23", card: "#1a1a1d", cardSel: "#222226", worker: "#17171a" };

export function graphLine(k) {
  return alpha(k.fg, 0.1);
}

function bgFor(k, s, kind) {
  if (!k.dark) return kind === "cardSel" ? s.cardSel : s.card;
  return NODE_BG[kind];
}

export function toneColor(tone, k) {
  if (tone === "red") return k.error;
  if (tone === "amber") return k.warning;
  if (tone === "working") return k.working;
  if (tone === "blue") return k.done;
  if (tone === "green") return k.success;
  return k.dim;
}

export function Stem(k, width = GRAPH.stem) {
  return div().flex_none().w(width).h(1).bg(graphLine(k));
}

function Gutter(idx, count, k, width) {
  const line = graphLine(k);
  if (count <= 1) {
    return v_flex().flex_none().w(width).justify_center().child(div().w_full().h(1).bg(line));
  }
  return v_flex()
    .flex_none()
    .w(width)
    .child(div().flex_1().w(1).when(idx > 0, (e) => e.bg(line)))
    .child(div().flex_none().w_full().h(1).bg(line))
    .child(div().flex_1().w(1).when(idx < count - 1, (e) => e.bg(line)));
}

export function TreeBranches(items, renderItem, k, { gutter = GRAPH.gutter, pad = GRAPH.rowPad } = {}) {
  const list = items ?? [];
  const count = list.length;
  return v_flex()
    .flex_none()
    .children(
      list.map((item, idx) =>
        h_flex()
          .flex_none()
          .items_stretch()
          .child(Gutter(idx, count, k, gutter))
          .child(h_flex().flex_none().py(pad).items_center().child(renderItem(item, idx))),
      ),
    );
}

export function Subtree(node, kids, renderKid, k, opts = {}) {
  if (!kids?.length) return h_flex().flex_none().items_center().child(node);
  return h_flex()
    .flex_none()
    .items_center()
    .child(node)
    .child(Stem(k, opts.stem ?? GRAPH.stem))
    .child(TreeBranches(kids, renderKid, k, opts));
}

// Top-level tree whose root sits on the first row: the root stays visible at the top of tall stacks and its
// stem meets the trunk exactly at the first child's midpoint (rows stretch; no measured heights).
export function RootedTree(node, nodeW, kids, renderKid, k, { stem = GRAPH.stem, gutter = GRAPH.gutter, pad = GRAPH.rowPad } = {}) {
  const list = kids ?? [];
  if (!list.length) return h_flex().flex_none().items_center().child(node);
  const count = list.length;
  return v_flex()
    .flex_none()
    .children(
      list.map((item, idx) =>
        h_flex()
          .flex_none()
          .items_stretch()
          .child(
            idx === 0
              ? h_flex().flex_none().items_center().child(node).child(Stem(k, stem))
              : div().flex_none().w(nodeW + stem),
          )
          .child(Gutter(idx, count, k, gutter))
          .child(h_flex().flex_none().py(pad).items_center().child(renderKid(item, idx))),
      ),
    );
}

export function EdgeSlot(label, tone, k, width = GRAPH.edge, bg = null) {
  const line = graphLine(k);
  if (!label) return div().flex_none().w(width).h(1).bg(line);
  return h_flex()
    .flex_none()
    .w(width)
    .items_center()
    .child(div().flex_none().w(4).h(1).bg(line))
    .child(div().flex_none().px(4).max_w(width - 12).truncate().bg(bg ?? k.bg).text_size(10).text_color(toneColor(tone, k)).child(label))
    .child(div().flex_1().min_w(4).h(1).bg(line));
}

function IconBtn(id, icon, tooltip, onClick, k) {
  return Button(
    id,
    {
      icon,
      variant: "ghost",
      size: "icon-sm",
      tooltip,
      onClick: (e, cx) => {
        cx.stop_propagation();
        onClick?.(e, cx);
      },
    },
    k,
  );
}

function addrTail(addr) {
  const s = String(addr ?? "");
  const i = s.lastIndexOf("/");
  return i >= 0 ? s.slice(i + 1) : s;
}

export function LeadNode(
  id,
  root,
  { statsLine = "", onClick = null, onFocus = null, onSettings = null, selected = false, quiet = false, width = GRAPH.leadW } = {},
  k,
  s,
) {
  const isHub = root?.kind === "hub";
  const live = Boolean(root?.live);
  const border = quiet
    ? root?.status === "blocked" || root?.status === "error"
      ? alpha(k.error, 0.45)
      : s.cardLine
    : isHub
    ? k.dark
      ? "#34343c"
      : s.cardLine
    : live
      ? alpha(k.success, 0.32)
      : alpha(k.warning, 0.36);
  const kindLabel =
    root?.kind === "coordinator"
      ? "Coordinator"
      : root?.kind === "detected-lead"
        ? "Detected lead"
        : isHub
          ? "Workspace"
          : root?.label || "Agent";
  const title = isHub ? root?.title || "Workspace" : `${addrTail(root?.address)} · ${root?.tool && root.tool !== "Agent" ? root.tool : root?.name || ""}`;
  const sub = isHub ? root?.subtitle || "" : root?.name && root.name !== root?.tool ? root.name : root?.modeLabel || "";

  return v_flex()
    .id(id)
    .flex_none()
    .w(width)
    .px(12)
    .py(10)
    .gap(4)
    .rounded(8)
    .bg(bgFor(k, s, "lead"))
    .border_1()
    .border_color(selected ? s.focus : border)
    .when(Boolean(onClick), (e) => e.cursor_pointer().hover((st) => st.border_color(s.focus)).on_click(onClick))
    .tooltip(
      isHub
        ? `${root?.title || "Workspace"} · ${root?.subtitle || ""}`
        : `${kindLabel} ${root?.address}${live ? "" : " (offline)"}${root?.unreadEvents ? ` · ${root.unreadEvents} unread events` : ""}`,
    )
    .child(
      h_flex()
        .flex_none()
        .h(16)
        .gap(6)
        .items_center()
        .child(isHub ? Icon("layers", { size: 12, color: k.dim }) : StatusDot(live ? root.status : "idle", k, 7))
        .child(
          div()
            .flex_1()
            .min_w(0)
            .truncate()
            .text_size(TEXT.xs)
            .text_color(live || isHub ? k.muted : k.warning)
            .child(live || isHub ? kindLabel : `${kindLabel} · offline`),
        )
        .when(Boolean(root?.unreadEvents), (h) => h.child(Mono(String(root.unreadEvents), { color: k.warning }, k)))
        .when(Boolean(root?.machine), (h) => h.child(Chip(root.machine, {}, k))),
    )
    .child(div().flex_none().truncate().text_size(TEXT.base).font_medium().text_color(k.fg).child(title))
    .when(Boolean(sub), (v) => v.child(div().flex_none().truncate().text_size(TEXT.xs).text_color(k.dim).child(sub)))
    .child(
      h_flex()
        .flex_none()
        .h(24)
        .gap(4)
        .items_center()
        .child(div().flex_1().min_w(0).truncate().text_size(TEXT.xs).text_color(k.muted).child(statsLine || "No activity"))
        .when(live && Boolean(onFocus), (h) => h.child(IconBtn(`${id}-focus`, "external", "Focus lead pane", onFocus, k)))
        .when(Boolean(onSettings), (h) => h.child(IconBtn(`${id}-more`, "more-horizontal", "Lead settings", onSettings, k))),
    );
}

export function cardBadge(branch) {
  if (branch.isDone) return { label: "Done", tone: null };
  if (branch.pendingAsks > 0) return { label: "Ask", tone: "red" };
  if (branch.hasHold) return { label: "Held", tone: "red" };
  if (branch.stale) return { label: "Stale", tone: "amber" };
  if (branch.pendingDecisions > 0) return { label: "Decision", tone: "blue" };
  if (branch.colKind === "gate") return { label: "Gate", tone: "blue" };
  return null;
}

export function CardNode(id, branch, { selected = false, onClick = null } = {}, k, s) {
  const pres = branch.presentation;
  const badge = cardBadge(branch);
  const scope = pres.scopes[0]?.short ?? null;
  const extra = [];
  if (branch.needs?.length) extra.push({ text: `needs ${branch.needs.join(", ")}`, color: k.dim });
  if (branch.overlaps?.length) extra.push({ text: `overlap ${branch.overlaps.join(", ")}`, color: k.warning });

  return v_flex()
    .id(id)
    .flex_none()
    .w(GRAPH.cardW)
    .px(12)
    .py(8)
    .gap(4)
    .rounded(8)
    .bg(bgFor(k, s, selected ? "cardSel" : "card"))
    .border_1()
    .border_color(selected ? s.focus : s.cardLine)
    .when(branch.isDone && !selected, (e) => e.opacity(0.6))
    .cursor_pointer()
    .hover((st) => st.bg(bgFor(k, s, "cardSel")).border_color(selected ? s.focus : s.cardLineHover))
    .when(Boolean(onClick), (e) => e.on_click(onClick))
    .child(
      h_flex()
        .flex_none()
        .h(18)
        .gap(6)
        .items_center()
        .child(Mono(branch.card.id, { color: k.muted }, k))
        .when(Boolean(pres.issue), (h) => h.child(Chip(pres.issue, {}, k)))
        .when(Boolean(scope), (h) => h.child(div().flex_none().max_w(72).truncate().text_size(TEXT.xs).text_color(k.dim).child(scope)))
        .child(div().flex_1())
        .when(Boolean(badge), (h) => h.child(Tag(badge.label, { tone: badge.tone }, k))),
    )
    .child(
      div()
        .flex_none()
        .max_h(34)
        .overflow_hidden()
        .text_size(TEXT.sm)
        .line_height("17px")
        .whitespace_normal()
        .text_color(branch.isDone ? k.muted : k.fg)
        .child(pres.cleanTitle || branch.card.id),
    )
    .when(extra.length > 0, (v) =>
      v.child(
        h_flex()
          .flex_none()
          .h(14)
          .gap(8)
          .items_center()
          .children(extra.map((x) => div().flex_none().max_w(220).truncate().text_size(10).text_color(x.color).child(x.text))),
      ),
    );
}

export function WorkerNode(
  id,
  w,
  { selected = false, onClick = null, onFocus = null, onPeek = null, onLink = null, onTrack = null, trailing = null, width = GRAPH.workerW } = {},
  k,
  s,
) {
  const border = w.blocked ? alpha(k.error, 0.45) : w.working ? alpha(k.working, 0.35) : s.cardLine;
  const meta = [
    w.trackLabel,
    w.tool && w.tool !== "Agent" ? w.tool.toLowerCase() : null,
    w.machine,
    !w.live ? "offline" : null,
  ]
    .filter(Boolean)
    .join(" · ");
  const tip = w.softMatched
    ? `Matched by ${w.matchedTicket ?? "ticket"} · ${w.address}`
    : w.unlinked
      ? `Not tracked on any card · ${w.address}`
      : w.address;

  return v_flex()
    .id(id)
    .flex_none()
    .w(width)
    .pl(8)
    .pr(4)
    .py(4)
    .gap(0)
    .rounded(6)
    .bg(bgFor(k, s, "worker"))
    .border_1()
    .border_color(selected ? s.focus : border)
    .when(!w.live, (e) => e.opacity(0.6))
    .when(Boolean(onClick), (e) => e.cursor_pointer().hover((st) => st.border_color(selected ? s.focus : s.cardLineHover)).on_click(onClick))
    .tooltip(tip)
    .child(
      h_flex()
        .flex_none()
        .h(24)
        .gap(6)
        .items_center()
        .child(StatusDot(w.live ? w.status : "idle", k, 7))
        .child(div().flex_1().min_w(0).truncate().text_size(TEXT.sm).text_color(w.live ? k.fg : k.muted).child(w.name))
        .when(Boolean(onLink && w.softMatched && w.live), (h) => h.child(IconBtn(`${id}-link`, "link", `Link ${w.name} to this card`, onLink, k)))
        .when(Boolean(onTrack && w.unlinked), (h) =>
          h.child(
            Button(
              `${id}-track`,
              {
                label: "Track",
                variant: "ghost",
                size: "sm",
                tooltip: `Create a card for ${w.name}`,
                onClick: (e, cx) => {
                  cx.stop_propagation();
                  onTrack(e, cx);
                },
              },
              k,
            ),
          ),
        )
        .when(Boolean(onPeek && w.live), (h) => h.child(IconBtn(`${id}-peek`, "eye", "Peek", onPeek, k)))
        .when(Boolean(onFocus && w.live && w.hasPane), (h) => h.child(IconBtn(`${id}-focus`, "external", "Focus pane", onFocus, k))),
    )
    .when(Boolean(meta) || Boolean(trailing), (v) =>
      v.child(
        h_flex()
          .flex_none()
          .h(16)
          .pl(13)
          .pr(4)
          .gap(6)
          .items_center()
          .child(div().flex_1().min_w(0).truncate().font_family(monoFont()).text_size(10).text_color(k.dim).child(meta))
          .when(Boolean(trailing), (h) => h.child(trailing)),
      ),
    );
}

export function GraphToolbar(id, summary, controls, k, s) {
  return h_flex()
    .id(id)
    .flex_none()
    .h(32)
    .px(12)
    .gap(8)
    .items_center()
    .border_b_1()
    .border_color(s.lineSoft)
    .child(div().flex_1().min_w(0).truncate().text_size(TEXT.xs).text_color(k.muted).child(summary))
    .children(controls ?? []);
}

export function ToggleChip(id, label, active, onClick, k, s, tooltip = null) {
  let el = h_flex()
    .id(id)
    .flex_none()
    .h(22)
    .px(8)
    .items_center()
    .rounded(4)
    .text_size(TEXT.xs)
    .cursor_pointer()
    .when(active, (e) => e.bg(k.raised).text_color(k.fg))
    .when(!active, (e) => e.text_color(k.dim).hover((st) => st.text_color(k.muted).bg(s.field)))
    .on_click(onClick)
    .child(String(label));
  if (tooltip) el = el.tooltip(tooltip);
  return el;
}

export function CardRail(id, label, entries, { open = true, onToggle = null, onPick = null, selectedId = null } = {}, k, s) {
  return v_flex()
    .id(id)
    .flex_none()
    .px(12)
    .py(4)
    .gap(4)
    .border_t_1()
    .border_color(s.lineSoft)
    .child(
      h_flex()
        .id(`${id}-head`)
        .flex_none()
        .h(24)
        .gap(6)
        .items_center()
        .cursor_pointer()
        .on_click((_e, cx) => onToggle?.(cx))
        .child(Icon(open ? "chevron-down" : "chevron-right", { size: 12, color: k.dim }))
        .child(div().text_size(TEXT.xs).text_color(k.muted).child(`${label} · ${entries.length}`)),
    )
    .when(open, (v) =>
      v.child(
        h_flex()
          .flex_none()
          .flex_wrap()
          .gap(4)
          .pb(4)
          .children(
            entries.map((e) => {
              const pres = e.presentation;
              const ref = pres.tickets[0]?.key ?? pres.issue ?? null;
              const sel = selectedId === e.card.id;
              return h_flex()
                .id(`${id}-chip-${e.card.id}`)
                .flex_none()
                .h(22)
                .px(8)
                .gap(4)
                .items_center()
                .rounded(4)
                .bg(sel ? k.raised : s.field)
                .border_1()
                .border_color(sel ? s.focus : alpha(k.fg, 0))
                .cursor_pointer()
                .hover((st) => st.bg(k.raised))
                .tooltip(pres.cleanTitle || e.card.id)
                .on_click((_ev, cx) => onPick?.(e, cx))
                .child(Mono(e.card.id, { color: k.muted }, k))
                .when(Boolean(ref), (h) => h.child(div().text_size(10).text_color(k.dim).child(`· ${ref}`)));
            }),
          ),
      ),
    );
}

export function graphSummary(graph) {
  const st = graph?.stats ?? {};
  const parts = [graph?.root?.kind === "hub" ? "No lead" : "1 lead"];
  if (st.workingCards) parts.push(`${st.workingCards} working`);
  if (st.activeCards) parts.push(`${st.activeCards} active`);
  if (st.unlinkedCount) parts.push(`${st.unlinkedCount} unlinked`);
  if (st.gateCount) parts.push(`${st.gateCount} gate`);
  if (st.askCount) parts.push(`${st.askCount} ask`);
  return parts.join(" · ");
}

function leadStats(graph) {
  const st = graph?.stats ?? {};
  const parts = [];
  if (st.liveWorkers) parts.push(`${st.liveWorkers} live`);
  if (st.workingCards) parts.push(`${st.workingCards} working`);
  if (st.gateCount) parts.push(`${st.gateCount} gate`);
  if (st.askCount) parts.push(`${st.askCount} ask`);
  return parts.join(" · ");
}

// Board graph: Lead → card strips → workers/sub-sessions, plus unlinked live sessions under the lead.
export function WorkspaceGraph(graph, h, ui, k, s) {
  const p = ui?.idPrefix ?? "wg";
  const sel = h?.selectedCardId ?? null;

  const renderWorker = (branch, path) => (w) =>
    Subtree(
      WorkerNode(
        `${p}-w-${path}-${w.address}`,
        w,
        {
          onClick: (_e, cx) => {
            h?.onFocus?.(w, cx);
          },
          onFocus: (_e, cx) => h?.onFocus?.(w, cx),
          onPeek: (_e, cx) => h?.onPeek?.(w, cx),
          onLink: branch ? (_e, cx) => h?.onLink?.(branch.card, w, cx) : null,
          onTrack: w.unlinked ? (_e, cx) => h?.onTrack?.(w, cx) : null,
        },
        k,
        s,
      ),
      w.children,
      renderWorker(branch, `${path}-${addrTail(w.address)}`),
      k,
      { stem: 12 },
    );

  const renderBranch = (depth) => (b) => {
    const card = CardNode(`${p}-c-${b.card.id}`, b, { selected: sel === b.card.id, onClick: (_e, cx) => h?.onSelectCard?.(b.card, cx) }, k, s);
    const kids = [...b.workers.map((w) => ({ w })), ...b.childBranches.map((cb) => ({ cb }))];
    return h_flex()
      .flex_none()
      .items_center()
      .child(EdgeSlot(b.edgeLabel, b.edgeTone, k, depth === 0 ? GRAPH.edge : 40))
      .child(
        Subtree(
          card,
          kids,
          (item) => (item.w ? renderWorker(b, b.card.id)(item.w) : renderBranch(depth + 1)(item.cb)),
          k,
        ),
      );
  };

  const tier1 = [...(graph?.branches ?? []).map((b) => ({ b })), ...(graph?.unlinked ?? []).map((u) => ({ u }))];
  const lead = LeadNode(
    `${p}-lead`,
    graph?.root ?? { kind: "hub", title: "Workspace" },
    {
      statsLine: leadStats(graph),
      onClick: graph?.root?.live ? (_e, cx) => h?.onFocus?.(graph.root, cx) : null,
      onFocus: (_e, cx) => h?.onFocus?.(graph.root, cx),
      onSettings: h?.onLeadSettings ? (_e, cx) => h.onLeadSettings(cx) : null,
    },
    k,
    s,
  );

  const canvas = tier1.length
    ? RootedTree(
        lead,
        GRAPH.leadW,
        tier1,
        (item) =>
          item.b
            ? renderBranch(0)(item.b)
            : h_flex().flex_none().items_center().child(EdgeSlot(null, null, k, GRAPH.edge)).child(renderWorker(null, "u")(item.u)),
        k,
      )
    : h_flex()
        .flex_none()
        .items_center()
        .gap(16)
        .child(lead)
        .child(div().text_size(TEXT.sm).text_color(k.dim).child(ui?.showAllCards ? "No cards yet" : "No active cards or live workers"));

  const st = graph?.stats ?? {};
  const controls = [
    h_flex()
      .id(`${p}-filter`)
      .flex_none()
      .p(2)
      .gap(2)
      .rounded(6)
      .bg(s.field)
      .child(ToggleChip(`${p}-filter-active`, "Active & live", !ui?.showAllCards, (_e, cx) => ui?.showAllCards && h?.onToggleShowAll?.(cx), k, s))
      .child(ToggleChip(`${p}-filter-all`, "All cards", Boolean(ui?.showAllCards), (_e, cx) => !ui?.showAllCards && h?.onToggleShowAll?.(cx), k, s)),
  ];
  if (st.doneCount > 0) {
    controls.push(
      ToggleChip(`${p}-show-done`, ui?.hideDone === false ? "Hide done" : `Show done · ${st.doneCount}`, ui?.hideDone === false, (_e, cx) => h?.onToggleDone?.(cx), k, s),
    );
  }

  const queued = graph?.queuedCards ?? [];
  const done = graph?.doneCards ?? [];
  const embedded = Boolean(ui?.embedded);
  const body = embedded
    ? div().id(`${p}-canvas`).flex_none().w_full().overflow_x_scrollbar().child(div().flex_none().p(16).child(canvas))
    : div().id(`${p}-canvas`).flex_1().min_h(0).min_w(0).overflow_scroll().child(div().flex_none().p(16).child(canvas));
  return v_flex()
    .id(`${p}-root`)
    .when(!embedded, (v) => v.flex_1().min_w(0).h_full().min_h(0))
    .when(embedded, (v) => v.flex_none().w_full())
    .child(GraphToolbar(`${p}-toolbar`, graphSummary(graph), controls, k, s))
    .child(body)
    .when(queued.length > 0, (v) =>
      v.child(
        CardRail(`${p}-rail-queued`, "Queued", queued, { open: ui?.queuedOpen !== false, onToggle: h?.onToggleQueued, onPick: (e, cx) => h?.onSelectCard?.(e.card, cx), selectedId: sel }, k, s),
      ),
    )
    .when(done.length > 0, (v) =>
      v.child(
        CardRail(`${p}-rail-done`, "Done", done, { open: Boolean(ui?.doneOpen), onToggle: h?.onToggleDoneRail, onPick: (e, cx) => h?.onSelectCard?.(e.card, cx), selectedId: sel }, k, s),
      ),
    );
}
