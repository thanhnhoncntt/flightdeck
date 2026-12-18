import { div } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { spaces, machines, run, closeOverlay, pickFiles, props } from "herdr";
import {
  tokens,
  surfaces,
  TEXT,
  RADIUS,
  Icon,
  Dot,
  SquareMark,
  StatusDot,
  Button,
  Tag,
  Segmented,
  ageText,
  alpha,
} from "./theme.js";
import { BUILTIN_SOUNDS, workspaceColor, formatCheckoutSummary } from "./store.js";
import {
  getBell,
  saveBell,
  playSound,
  openTab,
  openBoardCard,
  openBoardNeeds,
  getFocusState,
  focusLabelFor,
} from "./bridge.js";
import { act } from "./client.js";

const CATEGORIES = [
  { key: "blocked", label: "Needs input" },
  { key: "done", label: "Agent finished" },
  { key: "error", label: "Agent error" },
  { key: "routine", label: "Routines / Ask" },
  { key: "board", label: "Board gates" },
];
const LEVELS = ["system", "sound", "chip", "off"];
const VOLUMES = [0, 25, 50, 75, 100];

export default class BellPopover {
  init(p) {
    this.overlay = p?.overlay ?? props()?.overlay ?? null;
    this.tab = "unread";
    this.showMuted = false;
    this.busyKey = null;
    this.statusNote = null;
  }

  dismiss() {
    if (this.overlay) closeOverlay(this.overlay);
  }

  jumpTo(item, cx) {
    const bell = getBell();
    bell.markRead(item.key);
    saveBell();
    if (item.source === "board") {
      openBoardCard(item.workspaceId, item.cardId);
      this.dismiss();
      return;
    }
    if (item.source === "routine") {
      act("mark_read", { slug: item.slug, run_id: item.runId }, cx).catch(() => {});
      openTab("routines", "Routines");
      this.dismiss();
      return;
    }
    if (item.address) {
      if (item.hasPane) run("agent.focus", { terminal: item.address });
      else run("terminal.peek", { terminal: item.address });
    }
    this.dismiss();
  }

  answerApproval(item, choice, cx) {
    this.busyKey = item.key;
    cx.notify();
    cx.spawn(async (cx) => {
      const res = await act("answer", { slug: item.slug, run_id: item.runId, choice }, cx).catch((e) => ({
        ok: false,
        error: String(e),
      }));
      this.busyKey = null;
      if (res?.ok) {
        const bell = getBell();
        bell.markRead(item.key);
        item.ask = null;
        item.detail = `Answered: ${choice}`;
        saveBell();
        this.statusNote = res.note ?? `Sent: ${choice}`;
      } else {
        this.statusNote = res?.error ?? "Could not answer approval";
      }
      cx.notify();
    });
  }

  approveBoardGate(item, cx) {
    this.busyKey = item.key;
    cx.notify();
    cx.spawn(async (cx) => {
      const res = await act(
        "board.approve_card",
        { workspace_id: item.workspaceId, card_id: item.cardId, run_hook: true },
        cx,
      ).catch((e) => ({ ok: false, error: String(e) }));
      this.busyKey = null;
      if (res?.ok) {
        const bell = getBell();
        bell.items = bell.items.filter((x) => x.key !== item.key);
        bell.prevBoardGates.delete(item.key);
        saveBell();
        this.statusNote = res.note ?? `Approved ${item.cardId}`;
      } else {
        this.statusNote = res?.error ?? "Could not approve board gate";
      }
      cx.notify();
    });
  }

  pickSoundFile(cx) {
    cx.spawn(async (cx) => {
      try {
        const picked = await pickFiles({ prompt: "Choose notification sound", multiple: false });
        if (picked?.[0]) {
          getBell().setSound(picked[0]);
          saveBell();
          playSound(picked[0], getBell().settings.volume);
          cx.notify();
        }
      } catch {}
    });
  }

  render(cx) {
    const k = tokens();
    const s = surfaces(k);
    const bell = getBell();
    const workspaces = globalThis.__flightdeckBoard?.workspaces ?? [];
    const { ctx } = getFocusState();
    const focusLabel = focusLabelFor(ctx, workspaces);
    const focusTone = ctx.kind === "group" && ctx.group.toLowerCase() === "personal" ? "teal" : "blue";
    const { unread } = bell.countsForContext(workspaces, ctx);
    const { inFocus, outOfFocus } = bell.splitByContext(workspaces, ctx, { onlyUnread: this.tab === "unread" });

    return v_flex()
      .id("fd-bell-popover")
      .size_full()
      .bg(k.surface)
      .text_color(k.fg)
      .border_1()
      .border_color(k.border)
      .rounded(RADIUS.lg)
      .overflow_hidden()
      .child(
        h_flex()
          .flex_none()
          .px(12)
          .py(10)
          .gap(8)
          .items_center()
          .border_b_1()
          .border_color(s.line)
          .child(div().text_size(TEXT.sm).font_medium().text_color(k.fg).child("Notifications"))
          .child(Tag(focusLabel, { tone: focusTone }, k))
          .child(div().flex_1())
          .child(
            Button(
              "bell-open-queue",
              {
                label: "Open queue",
                variant: "ghost",
                size: "sm",
                onClick: () => {
                  openBoardNeeds();
                  this.dismiss();
                },
              },
              k,
            ),
          )
          .child(
            Button(
              "bell-settings-toggle",
              {
                icon: "sliders-horizontal",
                variant: this.tab === "settings" ? "secondary" : "ghost",
                size: "icon-sm",
                tooltip: this.tab === "settings" ? "Back to notifications" : "Notification settings",
                onClick: (_e, cx) => {
                  this.tab = this.tab === "settings" ? "unread" : "settings";
                  cx.notify();
                },
              },
              k,
            ),
          )
          .child(
            Button(
              "bell-close",
              { icon: "x", variant: "ghost", size: "icon-sm", tooltip: "Close", onClick: () => this.dismiss() },
              k,
            ),
          ),
      )
      .when(Boolean(this.statusNote), (e) =>
        e.child(
          h_flex()
            .flex_none()
            .px(12)
            .py(6)
            .gap(8)
            .items_center()
            .bg(alpha(k.done, 0.08))
            .border_b_1()
            .border_color(s.lineSoft)
            .text_size(TEXT.xs)
            .text_color(k.fg)
            .child(div().flex_1().truncate().child(this.statusNote))
            .child(
              Button(
                "bell-note-close",
                {
                  icon: "x",
                  variant: "ghost",
                  size: "icon-sm",
                  onClick: (_e, cx) => {
                    this.statusNote = null;
                    cx.notify();
                  },
                },
                k,
              ),
            ),
        ),
      )
      .when(this.tab !== "settings", (e) =>
        e
          .child(
            h_flex()
              .flex_none()
              .px(12)
              .py(8)
              .gap(8)
              .items_center()
              .border_b_1()
              .border_color(s.lineSoft)
              .child(
                Segmented(
                  "bell-tabs",
                  [
                    { id: "unread", label: "Unread", count: unread || null },
                    { id: "all", label: "All", count: bell.items.length || null },
                  ],
                  this.tab,
                  (id, cx) => {
                    this.tab = id;
                    cx.notify();
                  },
                  k,
                ),
              )
              .child(div().flex_1())
              .when(bell.counts().unread > 0, (h) =>
                h.child(
                  Button(
                    "bell-mark-all",
                    {
                      label: "Mark read",
                      variant: "ghost",
                      size: "sm",
                      onClick: (_e, cx) => {
                        bell.markAllRead();
                        saveBell();
                        act("mark_all_read", {}, cx).catch(() => {});
                        cx.notify();
                      },
                    },
                    k,
                  ),
                ),
              )
              .when(bell.items.some((x) => !x.unread), (h) =>
                h.child(
                  Button(
                    "bell-clear-read",
                    {
                      label: "Clear",
                      variant: "ghost",
                      size: "sm",
                      onClick: (_e, cx) => {
                        bell.clearRead();
                        saveBell();
                        cx.notify();
                      },
                    },
                    k,
                  ),
                ),
              ),
          )
          .child(
            v_flex()
              .id("bell-list")
              .flex_1()
              .w_full()
              .min_h(0)
              .p(8)
              .gap(4)
              .overflow_y_scrollbar()
              .when(!inFocus.length, (v) =>
                v.child(
                  v_flex()
                    .flex_none()
                    .py(28)
                    .items_center()
                    .gap(6)
                    .child(Icon("bell", { size: 18, color: k.dim }))
                    .child(
                      div()
                        .text_size(TEXT.sm)
                        .text_color(k.muted)
                        .child(`Nothing waiting in ${focusLabel}`),
                    ),
                ),
              )
              .children(inFocus.map((item) => this.renderRow(item, workspaces, bell, k, s, cx, false)))
              .when(outOfFocus.length > 0, (v) =>
                v
                  .child(
                    h_flex()
                      .flex_none()
                      .mt(4)
                      .px(10)
                      .py(8)
                      .gap(8)
                      .items_center()
                      .rounded(8)
                      .bg(s.lane)
                      .border_1()
                      .border_color(s.lineSoft)
                      .child(Icon("bell-off", { size: 13, color: k.dim }))
                      .child(
                        div()
                          .flex_1()
                          .min_w(0)
                          .whitespace_normal()
                          .text_size(TEXT.xs)
                          .text_color(k.dim)
                          .child(`${outOfFocus.length} outside ${focusLabel} muted (no sound/popup)`),
                      )
                      .child(
                        Button(
                          "bell-toggle-muted",
                          {
                            label: this.showMuted ? "Hide" : "Peek",
                            variant: "ghost",
                            size: "sm",
                            onClick: (_e, cx) => {
                              this.showMuted = !this.showMuted;
                              cx.notify();
                            },
                          },
                          k,
                        ),
                      ),
                  )
                  .when(this.showMuted, (m) =>
                    m.children(outOfFocus.map((item) => this.renderRow(item, workspaces, bell, k, s, cx, true))),
                  ),
              ),
          ),
      )
      .when(this.tab === "settings", (e) => e.child(this.renderSettings(bell, k, s, cx)));
  }

  renderRow(item, workspaces, bell, k, s, cx, mutedOutOfFocus) {
    const mutedSpace = item.spaceId && bell.settings.mutedSpaces.includes(item.spaceId);
    const isApproval = item.kind === "approval" && item.ask?.choices?.length;
    const isBoardGate = item.source === "board" && item.kind === "approval";
    const needsDecision = isBoardGate && (item.pendingDecisions ?? 0) > 0;
    const needsAnswer = isBoardGate && Boolean(item.askId);
    const canQuickApprove = isBoardGate && !needsAnswer && !item.staleEvidence && !item.holdReason && !needsDecision;
    const busy = this.busyKey === item.key;

    const ws = item.workspaceId ? workspaces.find((w) => w.id === item.workspaceId) : null;
    const markColor = ws ? workspaceColor(ws) : workspaceColor({ id: item.spaceName || "local", group: item.group || "Personal" });
    const dotColor =
      item.holdReason || item.staleEvidence || item.kind === "error" || item.kind === "blocked"
        ? k.error
        : item.kind === "approval"
          ? k.done
          : item.kind === "done"
            ? k.success
            : k.dim;

    const metaParts = [
      item.group || ws?.group || null,
      ws?.name || item.spaceName || "Local",
      item.machine || ((ws?.checkouts ?? []).length > 1 ? "This Mac" : null),
      item.detail || null,
      ageText(item.at) || null,
    ].filter(Boolean);

    return v_flex()
      .id(`bell-item-${mutedOutOfFocus ? "m-" : ""}${item.key}`)
      .flex_none()
      .px(10)
      .py(8)
      .gap(6)
      .rounded(8)
      .bg(s.card)
      .border_1()
      .border_color(s.lineSoft)
      .when(mutedOutOfFocus, (el) => el.opacity(0.6))
      .hover((st) => st.bg(s.cardHover).border_color(k.border))
      .child(
        h_flex()
          .gap(8)
          .items_start()
          .child(
            div()
              .pt(4)
              .child(
                item.source === "board"
                  ? SquareMark(markColor, 8)
                  : StatusDot(item.kind === "approval" ? "waiting_approval" : item.kind, k, 7),
              ),
          )
          .child(
            v_flex()
              .id(`bell-jump-${mutedOutOfFocus ? "m-" : ""}${item.key}`)
              .flex_1()
              .min_w(0)
              .gap(2)
              .cursor_pointer()
              .on_click((_e, cx) => this.jumpTo(item, cx))
              .child(
                div()
                  .truncate()
                  .text_size(TEXT.sm)
                  .font_medium()
                  .text_color(item.unread ? k.fg : k.muted)
                  .child(item.title),
              )
              .child(
                h_flex()
                  .gap(4)
                  .items_center()
                  .child(div().flex_1().min_w(0).truncate().text_size(TEXT.xs).text_color(k.dim).child(metaParts.join(" · ")))
                  .when(Boolean(mutedSpace), (h) => h.child(Icon("volume-x", { size: 11, color: k.dim }))),
              ),
          )
          .child(
            h_flex()
              .flex_none()
              .gap(3)
              .items_center()
              .when(item.unread, (h) => h.child(Dot(dotColor, 6)))
              .child(
                Button(
                  `bell-unread-${mutedOutOfFocus ? "m-" : ""}${item.key}`,
                  {
                    icon: item.unread ? "check" : "circle-dot",
                    variant: "ghost",
                    size: "icon-sm",
                    tooltip: item.unread ? "Mark read" : "Mark unread",
                    onClick: (_e, cx) => {
                      bell.toggleUnread(item.key);
                      saveBell();
                      cx.notify();
                    },
                  },
                  k,
                ),
              ),
          ),
      )
      .when(Boolean(isApproval), (v) =>
        v.child(
          h_flex()
            .pl(17)
            .gap(6)
            .flex_wrap()
            .children(
              item.ask.choices.map((choice, idx) =>
                Button(
                  `bell-ask-${mutedOutOfFocus ? "m-" : ""}${item.key}-${idx}`,
                  {
                    label: busy ? "Sending…" : choice,
                    variant: idx === 0 ? "primary" : "secondary",
                    size: "sm",
                    disabled: busy,
                    onClick: (_e, cx) => this.answerApproval(item, choice, cx),
                  },
                  k,
                ),
              ),
            ),
        ),
      )
      .when(Boolean(isBoardGate), (v) =>
        v.child(
          h_flex()
            .pl(17)
            .gap(6)
            .items_center()
            .when(canQuickApprove, (h) =>
              h.child(
                Button(
                  `bell-board-approve-${mutedOutOfFocus ? "m-" : ""}${item.key}`,
                  {
                    label: busy ? "Approving…" : (item.approveLabel || "Approve"),
                    icon: "check",
                    variant: "secondary",
                    size: "sm",
                    disabled: busy,
                    onClick: (_e, cx) => this.approveBoardGate(item, cx),
                  },
                  k,
                ),
              ),
            )
            .when(!canQuickApprove, (h) =>
              h.child(
                Tag(
                  needsAnswer ? "Question" : needsDecision ? "Decision" : item.holdReason ? "On hold" : "Outdated",
                  { tone: needsAnswer || needsDecision ? "blue" : item.holdReason ? "red" : "amber" },
                  k,
                ),
              ),
            )
            .child(
              Button(
                `bell-board-open-${mutedOutOfFocus ? "m-" : ""}${item.key}`,
                {
                  label: needsAnswer ? "Reply" : "Open",
                  variant: "ghost",
                  size: "sm",
                  tooltip: needsAnswer ? item.question || null : null,
                  onClick: (_e, cx) => this.jumpTo(item, cx),
                },
                k,
              ),
            ),
        ),
      );
  }

  renderSettings(bell, k, s, cx) {
    const st = bell.settings;
    const spList = spaces() ?? [];
    const machineSet = new Set([
      "local",
      ...(machines() ?? []).map((m) => m?.name).filter(Boolean),
      ...spList.map((sp) => sp.machine).filter(Boolean),
    ]);
    const soundName = st.soundPath ? st.soundPath.split("/").pop() : "None";

    return v_flex()
      .id("bell-settings")
      .flex_1()
      .w_full()
      .min_h(0)
      .p(12)
      .gap(14)
      .overflow_y_scrollbar()
      .child(
        v_flex()
          .flex_none()
          .gap(8)
          .child(div().text_size(TEXT.sm).font_medium().text_color(k.muted).child("Notification levels"))
          .children(
            CATEGORIES.map((cat) =>
              h_flex()
                .gap(8)
                .items_center()
                .child(div().flex_1().text_size(TEXT.sm).text_color(k.fg).child(cat.label))
                .child(
                  Segmented(
                    `bell-lvl-${cat.key}`,
                    LEVELS.map((lvl) => ({ id: lvl, label: lvl })),
                    st.levels[cat.key] ?? "chip",
                    (lvl, cx) => {
                      bell.setLevel(cat.key, lvl);
                      saveBell();
                      cx.notify();
                    },
                    k,
                  ),
                ),
            ),
          ),
      )
      .child(div().h(1).bg(s.lineSoft))
      .child(
        v_flex()
          .flex_none()
          .gap(8)
          .child(
            h_flex()
              .items_center()
              .child(div().flex_1().text_size(TEXT.sm).font_medium().text_color(k.muted).child("Sound & volume"))
              .child(
                Button(
                  "sound-test",
                  {
                    label: "Test",
                    icon: "play",
                    variant: "secondary",
                    size: "sm",
                    onClick: () => playSound(st.soundPath, st.volume),
                  },
                  k,
                ),
              ),
          )
          .child(
            h_flex()
              .gap(6)
              .items_center()
              .child(div().flex_1().truncate().text_size(TEXT.xs).text_color(k.dim).child(`Current: ${soundName}`))
              .child(
                Button(
                  "sound-pick",
                  {
                    label: "Choose file…",
                    icon: "folder",
                    variant: "ghost",
                    size: "sm",
                    onClick: (_e, cx) => this.pickSoundFile(cx),
                  },
                  k,
                ),
              ),
          )
          .child(
            h_flex()
              .gap(4)
              .flex_wrap()
              .children(
                BUILTIN_SOUNDS.map((b, i) =>
                  Button(
                    `snd-${i}`,
                    {
                      label: b.label.replace(" (macOS)", ""),
                      variant: st.soundPath === b.path ? "primary" : "secondary",
                      size: "sm",
                      onClick: (_e, cx) => {
                        bell.setSound(b.path);
                        saveBell();
                        playSound(b.path, st.volume);
                        cx.notify();
                      },
                    },
                    k,
                  ),
                ),
              ),
          )
          .child(
            h_flex()
              .gap(8)
              .items_center()
              .child(div().text_size(TEXT.xs).text_color(k.dim).child("Volume"))
              .child(
                Segmented(
                  "bell-vol",
                  VOLUMES.map((v) => ({ id: String(v), label: `${v}%` })),
                  String(st.volume),
                  (v, cx) => {
                    const num = Number(v);
                    bell.setVolume(num);
                    saveBell();
                    if (num > 0) playSound(st.soundPath, num);
                    cx.notify();
                  },
                  k,
                ),
              ),
          ),
      )
      .child(div().h(1).bg(s.lineSoft))
      .child(
        v_flex()
          .flex_none()
          .gap(4)
          .child(div().text_size(TEXT.sm).font_medium().text_color(k.muted).child("Mute by space"))
          .child(div().pb(4).text_size(TEXT.xs).text_color(k.dim).child("Silences popups and sound, keeps the unread dot"))
          .children(
            spList.map((sp) => {
              const muted = st.mutedSpaces.includes(sp.id);
              return h_flex()
                .id(`ws-mute-${sp.id}`)
                .h(28)
                .px(8)
                .gap(8)
                .items_center()
                .rounded(6)
                .cursor_pointer()
                .hover((st2) => st2.bg(s.field))
                .on_click((_e, cx) => {
                  bell.toggleMuteSpace(sp.id);
                  saveBell();
                  cx.notify();
                })
                .child(Icon(muted ? "volume-x" : "volume-2", { size: 13, color: muted ? k.error : k.muted }))
                .child(div().flex_1().truncate().text_size(TEXT.sm).child(sp.machine ? `${sp.name} · ${sp.machine}` : sp.name))
                .child(div().text_size(TEXT.xs).text_color(muted ? k.error : k.dim).child(muted ? "Muted" : "Active"));
            }),
          )
          .children(
            (globalThis.__flightdeckBoard?.workspaces ?? []).map((ws) => {
              const spaceId = `board:${ws.id}`;
              const muted = st.mutedSpaces.includes(spaceId);
              return h_flex()
                .id(`ws-mute-board-${ws.id}`)
                .h(28)
                .px(8)
                .gap(8)
                .items_center()
                .rounded(6)
                .cursor_pointer()
                .hover((st2) => st2.bg(s.field))
                .on_click((_e, cx) => {
                  bell.toggleMuteSpace(spaceId);
                  saveBell();
                  cx.notify();
                })
                .child(Icon(muted ? "volume-x" : "volume-2", { size: 13, color: muted ? k.error : k.muted }))
                .child(div().flex_1().truncate().text_size(TEXT.sm).child(ws.name))
                .when((ws.checkouts ?? []).length > 1 || Boolean(ws.remote_machine), (h) =>
                  h.child(div().flex_none().text_size(TEXT.xs).text_color(k.dim).child(formatCheckoutSummary(ws))),
                )
                .child(div().text_size(TEXT.xs).text_color(muted ? k.error : k.dim).child(muted ? "Muted" : "Active"));
            }),
          ),
      )
      .child(div().h(1).bg(s.lineSoft))
      .child(
        v_flex()
          .flex_none()
          .gap(4)
          .child(div().text_size(TEXT.sm).font_medium().text_color(k.muted).child("Machines"))
          .children(
            [...machineSet].map((m) => {
              const muted = st.mutedMachines.includes(m);
              return h_flex()
                .id(`mach-mute-${m}`)
                .h(28)
                .px(8)
                .gap(8)
                .items_center()
                .rounded(6)
                .cursor_pointer()
                .hover((st2) => st2.bg(s.field))
                .on_click((_e, cx) => {
                  bell.toggleMuteMachine(m);
                  saveBell();
                  cx.notify();
                })
                .child(Icon(m === "local" ? "terminal" : "server", { size: 13, color: muted ? k.dim : k.info }))
                .child(div().flex_1().text_size(TEXT.sm).child(m === "local" ? "This computer" : m))
                .child(div().text_size(TEXT.xs).text_color(muted ? k.error : k.success).child(muted ? "Muted" : "Enabled"));
            }),
          ),
      );
  }
}
