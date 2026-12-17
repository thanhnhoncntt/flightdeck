import { div } from "gpui-kit";
import { h_flex } from "gpui-base";
import { agents, terminals, spaces, focused, checking } from "herdr";
import { tokens, RADIUS, Icon } from "./theme.js";
import { subscribeHub } from "./client.js";
import { buildNeedsQueue } from "./store.js";
import {
  getBell,
  saveBell,
  syncDockBadge,
  deliverAll,
  openTab,
  openBellPopover,
  getFocusState,
  focusLabelFor,
} from "./bridge.js";

export default class BarView {
  init(_props, cx) {
    this.routines = globalThis.__flightdeckRoutines ?? null;
    this.board = globalThis.__flightdeckBoard ?? null;
    this.hubState = "idle";
    this.debounceTimer = null;
    this.sub = subscribeHub(cx, {
      onRoutines: (val, cx) => {
        this.routines = val;
        const bell = getBell();
        const focusCtx = { ctx: getFocusState().ctx, workspaces: this.board?.workspaces ?? [] };
        const { changed, deliveries } = bell.observeRoutines(val, Date.now(), focusCtx);
        if (changed) saveBell();
        if (deliveries.length) deliverAll(deliveries);
        cx.notify();
      },
      onBoard: (val, cx) => {
        this.board = val;
        const bell = getBell();
        const focusCtx = { ctx: getFocusState().ctx, workspaces: val?.workspaces ?? [] };
        const { changed, deliveries } = bell.observeBoardGates(val, Date.now(), focusCtx);
        if (changed) saveBell();
        if (deliveries.length) deliverAll(deliveries);
        cx.notify();
      },
      onState: (st, cx) => {
        this.hubState = st;
        cx.notify();
      },
    });
    syncDockBadge();
  }

  close() {
    this.debounceTimer?.cancel();
    this.debounceTimer = null;
    this.sub?.stop();
  }

  command(cmd) {
    if (cmd === "bell") openBellPopover();
    else if (cmd === "board") openTab("board", "Board");
    else if (cmd === "swarm") openTab("swarm", "Swarm");
    else if (cmd === "routines") openTab("routines", "Routines");
  }

  render(cx) {
    const k = tokens();
    const bell = getBell();
    const { ctx } = getFocusState();
    const workspaces = this.board?.workspaces ?? [];
    const liveAgents = agents() ?? [];
    const liveTerms = terminals() ?? [];
    const liveSpaces = spaces() ?? [];
    const focusCtx = { ctx, workspaces };

    if (!checking()) {
      const { changed, deliveries, nextCheckInMs } = bell.observeAgents(
        liveAgents,
        liveTerms,
        liveSpaces,
        focused(),
        Date.now(),
        focusCtx,
      );
      if (changed) saveBell();
      if (deliveries.length) deliverAll(deliveries);
      else syncDockBadge();

      const delay = Number.isFinite(nextCheckInMs) ? Math.round(Math.max(50, nextCheckInMs + 50)) : null;
      if (delay !== null && !this.debounceTimer) {
        this.debounceTimer = cx.timer.after(delay, (cx) => {
          this.debounceTimer = null;
          cx.notify();
        });
      } else if (delay === null && this.debounceTimer) {
        this.debounceTimer.cancel();
        this.debounceTimer = null;
      }
    }

    const needsQueue = buildNeedsQueue(this.board, ctx, liveAgents, liveTerms);
    const needsCount = needsQueue.counts.total;
    const pendingAsks = (this.routines?.pending_asks ?? []).length;
    const bellCounts = bell.countsForContext(workspaces, ctx);
    const focusLabel = focusLabelFor(ctx, workspaces);

    const iconBtn = (id, icon, tooltip, onClick, { badge = 0, badgeColor = k.done, dot = false, dotColor = k.done } = {}) =>
      h_flex()
        .id(id)
        .size(28)
        .flex_none()
        .relative()
        .items_center()
        .justify_center()
        .rounded(RADIUS.md)
        .cursor_pointer()
        .text_color(k.muted)
        .hover((s) => s.bg(k.hover).text_color(k.fg))
        .on_mouse_down("left", (_e, cx) => cx.stop_propagation())
        .on_click(onClick)
        .tooltip(tooltip)
        .child(Icon(icon, { size: 15, color: k.muted }))
        .when(badge > 0, (e) =>
          e.child(
            h_flex()
              .h(15)
              .min_w(15)
              .px(4)
              .absolute()
              .top(0)
              .right(0)
              .items_center()
              .justify_center()
              .rounded(8)
              .bg(badgeColor)
              .text_size(10)
              .font_semibold()
              .text_color(k.primaryFg)
              .child(badge > 99 ? "99+" : String(badge)),
          ),
        )
        .when(badge === 0 && dot, (e) =>
          e.child(div().absolute().top(5).right(5).size(6).rounded(3).bg(dotColor)),
        );

    // Align to the bottom 35px strip just like Herdr's native sheet-tabs (TAB_HEIGHT = 35).
    return h_flex()
      .id("flightdeck-bar")
      .size_full()
      .pr(8)
      .items_end()
      .justify_end()
      .child(
        h_flex()
          .h(35)
          .gap(2)
          .items_center()
          .child(
            iconBtn(
              "fd-open-board",
              "kanban",
              needsCount ? `Board · ${needsCount} need you (${focusLabel})` : `Board (${focusLabel})`,
              () => openTab("board", "Board"),
              { badge: needsCount, badgeColor: k.done },
            ),
          )
          .child(
            iconBtn("fd-open-swarm", "layers", "Swarm Graph", () => openTab("swarm", "Swarm")),
          )
          .child(
            iconBtn(
              "fd-open-routines",
              "clock",
              pendingAsks ? `Routines · ${pendingAsks} waiting` : "Routines",
              () => openTab("routines", "Routines"),
              { dot: pendingAsks > 0, dotColor: k.working },
            ),
          )
          .child(
            iconBtn(
              "fd-open-bell",
              "bell",
              bellCounts.unread > 0
                ? `Notifications · ${bellCounts.unread} in ${focusLabel}`
                : bellCounts.mutedUnread > 0
                  ? `Notifications · ${bellCounts.mutedUnread} muted outside ${focusLabel}`
                  : "Notifications",
              () => openBellPopover(),
              {
                dot: bellCounts.unread > 0 || bellCounts.mutedUnread > 0,
                dotColor: bellCounts.unread > 0 ? k.done : k.dim,
              },
            ),
          ),
      );
  }
}
