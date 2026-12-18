import { div, image } from "gpui-kit";
import { h_flex, v_flex, Input, InputState, Textarea, TextareaState, Popover, ScrollHandle } from "gpui-base";
import { spaces, agents, terminals, machines, run, exec, home, pickFolder, checking } from "herdr";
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
  Badge,
  alpha,
  ageText,
  Mono,
  Chip,
  monoFont,
} from "./theme.js";
import { subscribeBoard, act, startHubNow } from "./client.js";
import { getFocusState, setFocusContext, setFollowHerdr } from "./bridge.js";
import {
  filterBoardCards,
  filterWorkspacesByContext,
  workspaceColor,
  workspaceMatchesSpace,
  dedupeLocalSpaces,
  planRunTarget,
  resolveActiveCardAgent,
  findUnlinkedLiveSessions,
  buildNeedsQueue,
  canApproveWithDecisions,
  countPendingDecisions,
  reorderColumns,
  removeColumnWithFallback,
  orderTracks,
  trackDeps,
  machineOf,
  gateHookLabel,
  hasPoSummary,
  formatCardPresentation,
  checkoutMachines,
  wsSyncBadge,
  parsePlanLinesToBatch,
  compactScope,
  resolveScreenshotPath,
  orchestrationModeOf,
  modeMeta,
  MODE_IDS,
  openAsks,
  isTerminalLive,
  workspaceLiveSessions,
  buildWorkspaceGraph,
} from "./store.js";
import { WorkspaceGraph } from "./graph.js";

const WORKFLOWS = [
  { id: "multi-repo-pr", name: "Multi-repo · PR review", desc: "Worktree per task, cross-model code review, product + lead sign-off" },
  { id: "multi-repo-mr", name: "Multi-repo · MR pipeline", desc: "GitLab merge requests, Jira-aligned stages, DDL guard" },
  { id: "monorepo-ui", name: "Monorepo · UI check", desc: "Isolated worktrees, screenshot check before PR" },
  { id: "shared-trunk", name: "Shared trunk · build lock", desc: "Scoped commits on master, one heavy build / iOS sim at a time" },
  { id: "simple", name: "Simple", desc: "Todo · Doing · Review · Done" },
];

const CANONICAL_LANES = [
  { id: "queue", name: "Todo", kind: "queue" },
  { id: "active", name: "Doing", kind: "active" },
  { id: "gate", name: "Needs review", kind: "gate" },
  { id: "done", name: "Done", kind: "done" },
];

const COLUMN_KINDS = [
  { id: "queue", label: "Queue" },
  { id: "active", label: "Working" },
  { id: "gate", label: "Review" },
  { id: "done", label: "Done" },
];

const RUN_TOOLS = [
  { id: "claude", label: "Claude Code" },
  { id: "codex", label: "Codex" },
  { id: "agy", label: "Antigravity" },
];

const GATE_HOOKS = [
  { id: "none", label: "None" },
  { id: "commit-trunk", label: "Commit trunk" },
  { id: "gh-merge-squash", label: "Squash PR" },
  { id: "gh-merge", label: "Merge PR" },
  { id: "gh-close-issue", label: "Close GH" },
];

function kindColor(kind, k) {
  if (kind === "active") return k.working;
  if (kind === "gate") return k.done;
  if (kind === "done") return k.success;
  return k.dim;
}

function spaceMachine(sp) {
  return sp?.machine || machineOf(sp?.id) || null;
}

function localSpaces() {
  return dedupeLocalSpaces(spaces() ?? []);
}

function remoteSpacesByMachine() {
  const groups = new Map();
  for (const sp of spaces() ?? []) {
    const mach = spaceMachine(sp);
    if (!mach) continue;
    if (!groups.has(mach)) groups.set(mach, []);
    const list = groups.get(mach);
    const label = sp.name || sp.folder || sp.id;
    if (!list.includes(label)) list.push(label);
  }
  return [...groups.entries()];
}

function remoteSpacesForMachine(mach) {
  if (!mach) return [];
  const byFolder = new Map();
  for (const sp of spaces() ?? []) {
    if (spaceMachine(sp) !== mach) continue;
    const key = sp.folder || sp.id || sp.name;
    if (!key || byFolder.has(key)) continue;
    byFolder.set(key, {
      id: sp.id,
      name: sp.name || sp.folder || sp.id,
      folder: sp.folder || "",
    });
  }
  return [...byFolder.values()];
}

function shortenPath(path) {
  if (!path) return "";
  try {
    const h = home();
    if (h && path.startsWith(h)) return `~${path.slice(h.length)}`;
  } catch {}
  return path;
}

function groupWorkspaces(workspaces) {
  const buckets = new Map();
  for (const ws of workspaces ?? []) {
    const g = ws.group || "Personal";
    if (!buckets.has(g)) buckets.set(g, []);
    buckets.get(g).push(ws);
  }
  const order = ["Company", "Personal"];
  return [...buckets.entries()].sort(([a], [b]) => {
    const ia = order.indexOf(a);
    const ib = order.indexOf(b);
    if (ia >= 0 && ib >= 0) return ia - ib;
    if (ia >= 0) return -1;
    if (ib >= 0) return 1;
    return a.localeCompare(b);
  });
}

function cardKey(wsId, cardId) {
  return `${wsId}:${cardId}`;
}

function fieldInput(state, k, s, { height = 30, flex = true } = {}) {
  let box = h_flex().h(height).px(10).items_center().rounded(6).bg(s.field);
  if (flex) box = box.flex_1().min_w(0);
  return box.child(Input.new(state).flex_1().h_full().text_size(TEXT.sm).text_color(k.fg));
}

export default class BoardView {
  init(p, cx) {
    this.data = globalThis.__flightdeckBoard ?? null;
    this.state = this.data ? "live" : "connecting";
    this.view = p?.view === "needs" || p?.view === "onboarding" ? p.view : "board";
    this.selectedScope = "all";
    this.selectedCard = p?.cardId && p?.workspaceId ? { wsId: p.workspaceId, cardId: p.cardId } : null;
    this.openMenu = null;
    this.composeColId = null;
    this.composeWsId = null;
    this.colDraft = null;
    this.colEditWsId = null;
    this.planningForWsId = null;
    this.expandedShots = new Set();
    this.bridgeRemoteOpen = false;
    this.bridgeMachine = null;
    this.bounceForKey = null;
    this.runPickerForKey = null;
    this.linkPickerForKey = null;
    this.sessionsTrayOpen = false;
    this.expandedSessionAddrs = new Set();
    this.runTool = "claude";
    this.runMachine = "local";
    this.viewMode = p?.viewMode === "graph" || p?.viewMode === "list" ? p.viewMode : "board";
    this.graphShowAll = Boolean(p?.graphShowAll);
    this.graphHideDone = true;
    this.graphQueuedOpen = true;
    this.graphDoneOpen = false;
    this.stageFilter = null;
    this.liveCtx = { spaces: [], explicit: new Set() };
    this.lanesScroll = null;
    try {
      this.lanesScroll = ScrollHandle.new();
    } catch {}
    this.revealSelected = Boolean(this.selectedCard);
    this.stagePickerOpen = false;
    this.showAllActivity = new Set();
    this.expandedSteps = new Set();
    this.pickedDecisions = new Map();
    this.detectCache = new Map();
    this.detectPending = new Set();
    this.obSelectedDir = null;
    this.obUserPicked = false;
    this.obWorkflow = null;
    this.obGroupOverride = null;
    this.obWorkflowOpen = false;
    this.showCustomFolder = false;
    this.lastActiveSpaceId = p?.workspaceId ? ((spaces() ?? []).find((sp) => sp.active)?.id ?? null) : null;
    this.pendingFocusWsId = p?.workspaceId ?? null;
    this.busy = null;
    this.toast = null;
    this.toastError = false;

    this.newCardTitle = InputState.new({ placeholder: "Task title…" });
    this.bounceNote = InputState.new({ placeholder: "What should the agent fix? (worktree stays intact)" });
    this.colNameInput = InputState.new({ placeholder: "Column name" });
    this.colApproveLabelInput = InputState.new({ placeholder: "Approve" });
    this.colPlaybookInput = InputState.new({ placeholder: "Playbook or skill (optional)" });
    this.initDirInput = InputState.new({ placeholder: "/path/to/project" });
    this.initNameInput = InputState.new({ placeholder: "Project name (optional)" });
    this.planBatchInput = TextareaState.new({
      placeholder: "Fix login retry [api, web]\n! Class: unified toast errors [web] (needs: D-101)",
      rows: 6,
    });
    this.bridgeWsIdInput = InputState.new({ placeholder: "Remote workspace ID (e.g. my-app)" });
    this.bridgeRootInput = InputState.new({ placeholder: "Remote folder (e.g. /Users/dev/my-app)" });
    this.bridgeLocalIdInput = InputState.new({ placeholder: "Local alias ID (optional)" });
    this.replyInput = InputState.new({ placeholder: "Answer the worker…" });
    this.followupInput = InputState.new({ placeholder: "Round-2 instructions for the same worker…" });
    this.followupForKey = null;
    this.coordAttachOpen = false;

    this.newCardTitle.on("submit", (_e, cx) => this.submitComposer(cx));
    this.bounceNote.on("submit", (_e, cx) => this.submitActiveBounce(cx));
    this.initDirInput.on("change", (_e, cx) => {
      const d = this.initDirInput.value().trim();
      if (d.startsWith("/") || d.startsWith("~")) this.ensureDetection(d, cx);
      cx.notify();
    });
    this.initNameInput.on("change", (_e, cx) => cx.notify());
    this.planBatchInput.on("change", (_e, cx) => cx.notify());
    this.bridgeWsIdInput.on("change", (_e, cx) => cx.notify());
    this.bridgeRootInput.on("change", (_e, cx) => cx.notify());
    this.bridgeLocalIdInput.on("change", (_e, cx) => cx.notify());
    this.replyInput.on("submit", (_e, cx) => this.submitActiveReply(cx));
    this.followupInput.on("submit", (_e, cx) => this.submitActiveFollowup(cx));

    this.consumeJump();
    this.sub = subscribeBoard(
      cx,
      (val, cx) => {
        this.data = val;
        this.consumeJump();
        cx.notify();
      },
      (st, cx) => {
        const prev = this.state;
        this.state = st;
        if (st === "live" && prev !== "live") {
          for (const [dir, rep] of [...this.detectCache.entries()]) {
            if (rep?._failed) this.detectCache.delete(dir);
          }
        }
        cx.notify();
      },
    );
  }

  close() {
    this.sub?.stop();
    try {
      this.lanesScroll?.release();
    } catch {}
    this.lanesScroll = null;
  }

  consumeJump() {
    const jump = globalThis.__flightdeckBoardJump;
    if (!jump) return;
    globalThis.__flightdeckBoardJump = null;
    if (jump.view === "needs") {
      this.view = "needs";
      this.openMenu = null;
      return;
    }
    this.view = "board";
    this.openMenu = null;
    this.colDraft = null;
    this.colEditWsId = null;
    this.planningForWsId = null;
    if (jump.workspaceId) {
      const workspaces = this.data?.workspaces ?? [];
      const { ctx } = getFocusState();
      const inCtx = filterWorkspacesByContext(workspaces, ctx).some((w) => w.id === jump.workspaceId);
      if (!inCtx) setFocusContext({ kind: "ws", wsId: jump.workspaceId });
    }
    if (jump.workspaceId && jump.cardId) {
      this.selectedCard = { wsId: jump.workspaceId, cardId: jump.cardId };
      this.stagePickerOpen = false;
      this.revealSelected = true;
      this.bounceForKey = jump.bounce ? cardKey(jump.workspaceId, jump.cardId) : null;
    }
    this.selectedScope = "all";
  }

  runAction(label, action, args, cx, after = null) {
    this.busy = label;
    cx.notify();
    cx.spawn(async (cx) => {
      const res = await act(action, args, cx).catch((e) => ({ ok: false, error: String(e) }));
      this.busy = null;
      this.toastError = !res?.ok;
      this.toast = res?.ok ? (res.note ?? `${label}: done`) : (res?.error ?? `${label}: failed`);
      if (res?.ok && after) after(res, cx);
      cx.notify();
    });
  }

  ensureDetection(dir, cx) {
    if (!dir || checking() || this.detectPending.has(dir)) return;
    const cached = this.detectCache.get(dir);
    if (cached && (!cached._failed || Date.now() < cached._retryAfter)) return;
    this.detectPending.add(dir);
    cx.spawn(async (asyncCx) => {
      const res = await act("board.detect", { dir }, asyncCx, { timeoutMs: 5000 }).catch(() => null);
      this.detectPending.delete(dir);
      const report = res?.ok ? (res.report ?? res) : null;
      if (report) {
        this.detectCache.set(dir, report);
      } else {
        this.detectCache.set(dir, {
          summary: "Local Space",
          suggested_preset: "simple",
          suggested_group: "Personal",
          _failed: true,
          _retryAfter: Date.now() + 10_000,
        });
      }
      asyncCx.notify();
    });
  }

  applyContext(nextCtx, cx, { fromHerdr = false } = {}) {
    this.pendingFocusWsId = null;
    if (!fromHerdr) {
      this.lastActiveSpaceId = (spaces() ?? []).find((sp) => sp.active)?.id ?? this.lastActiveSpaceId;
    }
    const followHerdr = !fromHerdr && nextCtx.kind !== "ws" ? false : null;
    setFocusContext(nextCtx, { followHerdr });
    this.selectedScope = "all";
    this.stageFilter = null;
    this.colDraft = null;
    this.colEditWsId = null;
    this.planningForWsId = null;
    this.composeColId = null;
    this.openMenu = null;
    this.stagePickerOpen = false;
    const workspaces = this.data?.workspaces ?? [];
    if (this.selectedCard) {
      const visible = filterWorkspacesByContext(workspaces, nextCtx);
      if (!visible.some((w) => w.id === this.selectedCard.wsId)) {
        this.selectedCard = null;
        this.bounceForKey = null;
        this.runPickerForKey = null;
      }
    }
    cx.notify();
  }

  syncHerdrSpace(workspaces) {
    if (checking() || !workspaces.length) return;
    const { ctx, followHerdr } = getFocusState();
    const activeSp = (spaces() ?? []).find((sp) => sp.active);
    if (!activeSp) return;
    if (this.lastActiveSpaceId === activeSp.id) return;
    this.lastActiveSpaceId = activeSp.id;
    if (!followHerdr) return;
    const matched = workspaces.find((w) => workspaceMatchesSpace(w, activeSp));
    if (matched && (ctx.kind !== "ws" || ctx.wsId !== matched.id)) {
      setFocusContext({ kind: "ws", wsId: matched.id }, { followHerdr: true });
    }
  }

  resolveContext(workspaces) {
    const focus = getFocusState();
    let ctx = focus.ctx;
    if (!workspaces.length) {
      return { ctx: { kind: "all" }, followHerdr: focus.followHerdr, list: [], singleWs: null, isMulti: false };
    }
    if (this.pendingFocusWsId && workspaces.some((w) => w.id === this.pendingFocusWsId)) {
      const target = { kind: "ws", wsId: this.pendingFocusWsId };
      this.pendingFocusWsId = null;
      if (ctx.kind !== "ws" || ctx.wsId !== target.wsId) {
        ctx = setFocusContext(target).ctx;
      }
    }
    if (workspaces.length === 1 && ctx.kind === "all") {
      return { ctx: { kind: "ws", wsId: workspaces[0].id }, followHerdr: focus.followHerdr, list: [workspaces[0]], singleWs: workspaces[0], isMulti: false };
    }
    if (ctx.kind === "ws" && !workspaces.some((w) => w.id === ctx.wsId)) {
      const activeSp = (spaces() ?? []).find((sp) => sp.active);
      const matched = activeSp ? workspaces.find((w) => workspaceMatchesSpace(w, activeSp)) : null;
      const fallback = matched ?? workspaces[0];
      if (this.pendingFocusWsId === ctx.wsId) {
        return { ctx: { kind: "ws", wsId: fallback.id }, followHerdr: focus.followHerdr, list: [fallback], singleWs: fallback, isMulti: false };
      }
      ctx = { kind: "ws", wsId: fallback.id };
      setFocusContext(ctx);
    }
    const list = filterWorkspacesByContext(workspaces, ctx);
    if (ctx.kind === "ws") {
      const ws = list[0] ?? workspaces[0];
      return { ctx, followHerdr: focus.followHerdr, list: [ws], singleWs: ws, isMulti: false };
    }
    return { ctx, followHerdr: focus.followHerdr, list, singleWs: null, isMulti: true };
  }

  contextMeta(resolved, allWorkspaces, k, s) {
    const { ctx, list, singleWs } = resolved;
    const plural = (n) => `${n} ${n === 1 ? "project" : "projects"}`;
    if (ctx.kind === "ws" && singleWs) {
      return {
        dot: workspaceColor(singleWs),
        group: singleWs.group || "Personal",
        title: singleWs.name,
        sub: singleWs.mode_label || "",
        isMulti: false,
      };
    }
    if (ctx.kind === "group") {
      const isCompany = ctx.group.toLowerCase() === "company";
      return {
        dot: isCompany ? s.company : s.personal,
        group: "Focus",
        title: ctx.group,
        sub: list.length ? `${plural(list.length)} · ${list.map((w) => w.name).join(", ")}` : `0 ${ctx.group} projects`,
        isMulti: true,
      };
    }
    return {
      dot: k.muted,
      group: null,
      title: "All projects",
      sub: plural(allWorkspaces.length),
      isMulti: true,
    };
  }

  pickedFor(wsId, card, dec) {
    const key = `${wsId}:${card.id}:${dec.id}`;
    if (this.pickedDecisions.has(key)) return this.pickedDecisions.get(key);
    return dec.picked ?? null;
  }

  pickedMapFor(wsId, card) {
    const decisions = {};
    for (const dec of card.decisions ?? []) {
      const picked = this.pickedFor(wsId, card, dec);
      if (picked !== null && picked !== undefined) decisions[dec.id] = picked;
    }
    return decisions;
  }

  approveCard(ws, card, cx) {
    const decisions = this.pickedMapFor(ws.id, card);
    for (const dec of card.decisions ?? []) {
      if (decisions[dec.id] === undefined) {
        this.toastError = false;
        this.toast = `Pick an option for "${dec.title}" before approving`;
        cx.notify();
        return;
      }
    }
    if (!canApproveWithDecisions(card, decisions)) return;
    const col = (ws.columns ?? []).find((c) => c.id === card.col);
    const args = { workspace_id: ws.id, card_id: card.id };
    if (Object.keys(decisions).length) args.decisions = decisions;
    if (col?.gate_hook && col.gate_hook !== "none") args.run_hook = true;
    this.runAction(`Approve ${card.id}`, "board.approve_card", args, cx, () => {
      this.bounceForKey = null;
    });
  }

  openScreenshot(ws, path, cx) {
    if (!path || checking() || ws?.remote_machine) return;
    let homeDir = null;
    try {
      homeDir = home();
    } catch {}
    const resolvedPath = resolveScreenshotPath(ws?.root, path, homeDir);
    if (!resolvedPath) return;
    cx.spawn(async () => {
      try {
        await exec("open", [resolvedPath]);
      } catch {}
    });
  }

  runAutopilotTick(ws, cx) {
    if (!ws?.id) return;
    this.openMenu = null;
    this.runAction("Autopilot tick", "board.autopilot_tick", { workspace_id: ws.id }, cx, (res) => {
      if (!res?.note) {
        const plans = Array.isArray(res?.plans) ? res.plans : [];
        const dispatched = plans.reduce(
          (acc, p) => acc + (Array.isArray(p?.dispatches) ? p.dispatches.length : 0),
          0,
        );
        this.toast = dispatched
          ? `Autopilot tick: ${dispatched} ${dispatched === 1 ? "task" : "tasks"} dispatched`
          : `Autopilot tick: nothing to dispatch for ${ws.name}`;
      }
    });
  }

  setMode(ws, mode, cx, extra = null) {
    if (!ws?.id || !MODE_IDS.includes(mode)) return;
    this.coordAttachOpen = false;
    const args = { workspace_id: ws.id, mode, ...(extra ?? {}) };
    this.runAction(`Set ${modeMeta(mode).label}`, "board.set_mode", args, cx, (res) => {
      if (!res?.note) this.toast = `${ws.name}: ${modeMeta(mode).label} mode`;
    });
  }

  spawnCoordinator(ws, cx, tool = "claude") {
    if (!ws?.id) return;
    this.openMenu = null;
    this.coordAttachOpen = false;
    this.runAction("Start lead", "board.spawn_coordinator", { workspace_id: ws.id, tool }, cx, (res) => {
      const plan = res.plan ?? res.run ?? res.run_plan ?? null;
      if (res.terminal && !plan) {
        this.focusTerminal(res.terminal);
        this.toastError = false;
        this.toast = res.note ?? `Coordinator ${res.terminal} is live for ${ws.name}`;
        return;
      }
      if (plan) {
        this.openRunPlan(ws, plan, { name: `${ws.id}-lead`, tool, task: `Coordinate ${ws.name}`, label: `${ws.name} lead` });
        if (!this.toastError) this.toast = `${this.toast}. Attach it once it is live`;
      }
    });
  }

  focusTerminal(addr) {
    if (!addr || checking()) return;
    const hasPane = (agents() ?? []).some((a) => a?.address === addr);
    run(hasPane ? "pane.focus" : "terminal.peek", { terminal: addr });
  }

  findCard(key) {
    if (!key) return null;
    for (const ws of this.data?.workspaces ?? []) {
      for (const card of ws.cards ?? []) {
        if (cardKey(ws.id, card.id) === key) return { ws, card };
      }
    }
    return null;
  }

  replyToAsk(ws, card, ask, escalate, cx) {
    if (!ws?.id || !card?.id || !ask?.id) return;
    const answer = this.replyInput.value().trim();
    if (!answer && !escalate) return;
    const args = { workspace_id: ws.id, card_id: card.id, ask_id: ask.id, answer };
    if (escalate) args.escalate_po = true;
    this.runAction(escalate ? `Ask PO on ${card.id}` : `Reply ${card.id}`, "board.reply", args, cx, (res) => {
      this.replyInput.set_value("");
      if (!res?.note) this.toast = escalate ? `Sent ${card.id} question to PO` : `Replied to ${card.id}`;
    });
  }

  submitActiveReply(cx) {
    const sel = this.selectedCard ? this.findCard(cardKey(this.selectedCard.wsId, this.selectedCard.cardId)) : null;
    const ask = sel ? openAsks(sel.card)[0] : null;
    if (ask) this.replyToAsk(sel.ws, sel.card, ask, false, cx);
  }

  sendFollowup(ws, card, cx) {
    const feedback = this.followupInput.value().trim();
    if (!ws?.id || !card?.id || !feedback) return;
    this.runAction(`Follow up ${card.id}`, "board.followup", { workspace_id: ws.id, card_id: card.id, feedback }, cx, (res) => {
      this.followupInput.set_value("");
      this.followupForKey = null;
      if (!res?.note) this.toast = res?.terminal ? `Sent follow-up to ${res.terminal}` : `Follow-up queued for ${card.id}`;
    });
  }

  submitActiveFollowup(cx) {
    const hit = this.findCard(this.followupForKey);
    if (hit) this.sendFollowup(hit.ws, hit.card, cx);
  }

  syncGitHub(ws, cx) {
    if (!ws?.id) return;
    this.openMenu = null;
    this.runAction(`Sync ${ws.gh_repo || "GitHub"}`, "board.sync_gh", { workspace_id: ws.id }, cx, (res) => {
      if (!res?.note && res?.report) {
        const r = res.report;
        const countOf = (v) => (Array.isArray(v) ? v.length : Number(v) || 0);
        this.toast = `Synced ${ws.gh_repo || ws.name}: ${countOf(r.created)} created, ${countOf(r.updated)} updated, ${countOf(r.skipped)} skipped`;
      }
    });
  }

  openPlanner(ws, cx) {
    if (!ws?.id) return;
    this.view = "board";
    this.openMenu = null;
    this.colDraft = null;
    this.colEditWsId = null;
    this.selectedCard = null;
    this.bounceForKey = null;
    this.runPickerForKey = null;
    this.linkPickerForKey = null;
    this.planningForWsId = ws.id;
    this.planBatchInput.focus();
    cx.notify();
  }

  submitPlanBatch(ws, items, cx) {
    if (!ws?.id || !items.length) return;
    const queueCol = (ws.columns ?? []).find((c) => c.kind === "queue")?.id ?? ws.columns?.[0]?.id ?? null;
    const payload = items.map((it) => ({
      title: it.title,
      ...(queueCol ? { col: queueCol } : {}),
      scopes: it.scopes,
      needs: it.needs,
      priority: it.priority,
    }));
    this.runAction(
      `Create ${items.length} ${items.length === 1 ? "card" : "cards"}`,
      "board.create_batch",
      { workspace_id: ws.id, items: payload },
      cx,
      (res) => {
        const count = Array.isArray(res?.cards) ? res.cards.length : items.length;
        this.planBatchInput.set_value("");
        this.planningForWsId = null;
        if (!res?.note) {
          this.toast = `Created ${count} ${count === 1 ? "card" : "cards"} in ${ws.name}`;
        }
      },
    );
  }

  startGrillMeSession(ws, cx) {
    if (!ws?.id) return;
    const localMachineId = this.data?.machine?.machine_id ?? null;
    const hasLocalCheckout = checkoutMachines(ws).some((m) => m.local);
    const target = planRunTarget(
      { machine: ws.remote_machine && !hasLocalCheckout ? ws.remote_machine : null, folder: null },
      ws,
      spaces() ?? [],
      localMachineId,
    );
    const scopesHint = (ws.scopes ?? []).length ? ` Available scopes: ${ws.scopes.join(", ")}.` : "";
    const draft = this.planBatchInput.value().trim();
    const draftHint = draft ? `\n\nDraft lines from PO:\n${draft}` : "";
    const prompt = [
      `Run a concise /grill-me planning interview with the Product Owner for workspace "${ws.name}" (${ws.id}).`,
      `Ask sharp clarifying questions about scope, acceptance criteria, dependencies, and priority before splitting work.${scopesHint}`,
      `Once aligned, create the board cards via \`flightdeck board batch --workspace ${ws.id}\`.${draftHint}`,
    ].join(" ");
    const tool = ws.autopilot_tool || this.runTool || "claude";
    const tabArgs = {
      name: `${ws.id}-plan`,
      argv: [tool],
      task: prompt,
      focus: true,
    };
    if (target.folder) tabArgs.folder = target.folder;
    if (target.spaceId) tabArgs.space = target.spaceId;
    if (!checking()) {
      if (target.command === "space.new") {
        run("space.new", { name: ws.name, tab: tabArgs.name, argv: tabArgs.argv, task: tabArgs.task, machine: target.machine, focus: true, ...(target.folder ? { folder: target.folder } : {}) });
      } else {
        run("tab.new", tabArgs);
      }
    }
    this.toastError = false;
    this.toast = `Started /grill-me session for ${ws.name}`;
    cx.notify();
  }

  bridgeRemoteProject(machine, cx) {
    const remote_ws_id = this.bridgeWsIdInput.value().trim();
    const remote_root = this.bridgeRootInput.value().trim();
    const local_id = this.bridgeLocalIdInput.value().trim();
    if (!machine || !remote_ws_id || !remote_root) return;
    const args = { machine, remote_ws_id, remote_root };
    if (local_id) args.local_id = local_id;
    this.runAction(`Bridge ${remote_ws_id}`, "board.register_remote", args, cx, (res) => {
      this.bridgeRemoteOpen = false;
      this.bridgeWsIdInput.set_value("");
      this.bridgeRootInput.set_value("");
      this.bridgeLocalIdInput.set_value("");
      this.view = "board";
      if (res?.workspace_id) {
        this.pendingFocusWsId = res.workspace_id;
        setFocusContext({ kind: "ws", wsId: res.workspace_id });
      }
    });
  }

  submitActiveBounce(cx) {
    if (!this.bounceForKey) return;
    const workspaces = this.data?.workspaces ?? [];
    for (const ws of workspaces) {
      for (const card of ws.cards ?? []) {
        if (cardKey(ws.id, card.id) === this.bounceForKey) {
          this.bounceCard(ws, card, cx);
          return;
        }
      }
    }
  }

  bounceCard(ws, card, cx) {
    const note = this.bounceNote.value().trim();
    const args = { workspace_id: ws.id, card_id: card.id };
    if (note) args.note = note;
    this.runAction(`Send back ${card.id}`, "board.bounce_card", args, cx, () => {
      this.bounceNote.set_value("");
      this.bounceForKey = null;
    });
  }

  revalidateCard(wsId, cardId, cx) {
    const ws = (this.data?.workspaces ?? []).find((w) => w.id === wsId);
    const card = (ws?.cards ?? []).find((c) => c.id === cardId);
    const existing = (Array.isArray(card?.evidence) ? card.evidence : []).filter(
      (ev) => ev?.text && String(ev.text).trim(),
    );
    const evidence = existing.length
      ? existing.map((ev) => ({ text: String(ev.text).trim(), ok: true }))
      : [{ text: "Marked current by human", ok: true }];
    const args = {
      workspace_id: wsId,
      card_id: cardId,
      evidence,
      summary: "Marked checks current",
    };
    if (typeof card?.head_sha === "string" && /^[0-9a-f]{4,64}$/i.test(card.head_sha.trim())) {
      args.head_sha = card.head_sha.trim();
    }
    this.runAction(`Mark checks current ${cardId}`, "board.revalidate_card", args, cx);
  }

  resumeCard(wsId, cardId, cx) {
    this.runAction(`Resume ${cardId}`, "board.resume_card", { workspace_id: wsId, card_id: cardId }, cx);
  }

  runMachineChoices(ws) {
    const checkouts = checkoutMachines(ws);
    if (checkouts.length > 1) {
      return checkouts.map((m) => ({
        id: m.id,
        label: m.online ? m.label : `${m.label} offline`,
        tooltip: [m.root ? shortenPath(m.root) : null, m.online ? null : "Offline"].filter(Boolean).join(" · ") || null,
      }));
    }
    const localId = this.data?.machine?.machine_id ?? null;
    return [
      { id: "local", label: "This Mac", tooltip: localId || null },
      ...(machines() ?? [])
        .map((m) => m?.name)
        .filter((n) => n && n !== localId)
        .map((n) => ({ id: n, label: n })),
    ];
  }

  runMachineFor(ws) {
    const choices = this.runMachineChoices(ws);
    if (choices.some((c) => c.id === this.runMachine)) return this.runMachine;
    return choices[0]?.id ?? "local";
  }

  trunkFor(ws, scope) {
    const repos = Array.isArray(ws?.repos) ? ws.repos : [];
    const needle = String(scope ?? "").replace(/\/+$/, "");
    const repo =
      repos.find((r) => r?.name === needle || String(r?.path ?? "").replace(/\/+$/, "") === needle) ??
      (repos.length === 1 ? repos[0] : null);
    return repo?.target || "master";
  }

  launchAgentForCard(ws, card, cx) {
    const chosen = this.runMachineFor(ws);
    const machineArg = chosen === "local" ? null : chosen;
    const args = { workspace_id: ws.id, card_id: card.id, tool: this.runTool };
    if (machineArg) args.machine = machineArg;
    this.runAction(`Start ${this.runTool}`, "board.prepare_run", args, cx, (res) => {
      this.runPickerForKey = null;
      this.openRunPlan(ws, res.plan ?? res.run ?? res.run_plan ?? res, {
        name: `${ws.id}-${card.id.toLowerCase()}`,
        tool: this.runTool,
        task: `${card.id}: ${card.title}`,
        label: card.id,
      });
    });
  }

  openRunPlan(ws, plan, { name, tool, task, label }) {
    const localMachineId = this.data?.machine?.machine_id ?? null;
    const target = planRunTarget(plan, ws, spaces() ?? [], localMachineId);
    const tabName = plan?.tab_name || name;
    const argv = Array.isArray(plan?.argv) && plan.argv.length ? plan.argv : [tool];
    const prompt = plan?.prompt || task;
    const where = target.machine || "This Mac";
    try {
      if (target.command === "space.new") {
        const spaceArgs = { name: ws.name, tab: tabName, argv, task: prompt, machine: target.machine, focus: true };
        if (target.folder) spaceArgs.folder = target.folder;
        run("space.new", spaceArgs);
      } else {
        const tabArgs = { name: tabName, argv, task: prompt, focus: true };
        if (target.folder) tabArgs.folder = target.folder;
        if (target.spaceId) tabArgs.space = target.spaceId;
        run("tab.new", tabArgs);
      }
      this.toastError = false;
      this.toast = `Started ${argv[0]} for ${label} on ${where}`;
    } catch (e) {
      this.toastError = true;
      this.toast = `Could not open a terminal on ${where}: ${String(e?.message ?? e)}`;
    }
  }

  openComposer(colId, resolved, cx) {
    this.view = "board";
    this.openMenu = null;
    this.composeColId = colId;
    if (this.stageFilter && this.stageFilter !== colId) this.stageFilter = null;
    if (resolved.isMulti) {
      this.composeWsId =
        this.composeWsId && resolved.list.some((w) => w.id === this.composeWsId)
          ? this.composeWsId
          : (resolved.list[0]?.id ?? null);
    } else {
      this.composeWsId = resolved.singleWs?.id ?? null;
    }
    this.newCardTitle.set_value("");
    this.newCardTitle.focus();
    cx.notify();
  }

  submitComposer(cx) {
    const title = this.newCardTitle.value().trim();
    if (!title) {
      this.composeColId = null;
      cx.notify();
      return;
    }
    const workspaces = this.data?.workspaces ?? [];
    const resolved = this.resolveContext(workspaces);
    const ws = resolved.isMulti
      ? workspaces.find((w) => w.id === this.composeWsId) ?? resolved.list[0]
      : resolved.singleWs;
    if (!ws) return;
    const cols = ws.columns ?? [];
    const colId = resolved.isMulti
      ? (cols.find((c) => c.kind === "queue")?.id ?? cols[0]?.id ?? null)
      : (cols.some((c) => c.id === this.composeColId) ? this.composeColId : (cols.find((c) => c.kind === "queue")?.id ?? cols[0]?.id ?? null));
    const scopes = !resolved.isMulti && this.selectedScope !== "all" ? [this.selectedScope] : [];
    this.runAction("Create task", "board.create_card", { workspace_id: ws.id, title, col: colId, scopes }, cx, (res) => {
      this.newCardTitle.set_value("");
      this.composeColId = null;
      if (res?.card_id) this.selectedCard = { wsId: ws.id, cardId: res.card_id };
    });
  }

  openColSettings(ws, colId, cx) {
    if (this.colDraft?.id === colId && this.colEditWsId === ws.id) {
      this.colDraft = null;
      this.colEditWsId = null;
      cx.notify();
      return;
    }
    const col = (ws.columns ?? []).find((c) => c.id === colId);
    if (!col) return;
    this.colDraft = { ...col };
    this.colEditWsId = ws.id;
    this.planningForWsId = null;
    this.openMenu = null;
    this.colNameInput.set_value(col.name || "");
    this.colApproveLabelInput.set_value(col.approve_label || "");
    this.colPlaybookInput.set_value(col.playbook || "");
    cx.notify();
  }

  addColumn(ws, cx) {
    const cols = [...(ws.columns ?? [])];
    const used = new Set(cols.map((c) => c.id));
    let n = cols.length + 1;
    while (used.has(`stage-${n}`)) n += 1;
    const insertAt = cols.length > 0 && cols[cols.length - 1].kind === "done" ? cols.length - 1 : cols.length;
    const nextCol = {
      id: `stage-${n}`,
      name: `Stage ${n}`,
      kind: "active",
      playbook: "",
      heavy_lock: false,
      diff_last_writer: false,
      requires_capability: null,
      ddl_lock: false,
      approve_label: null,
      approve_to: null,
      bounce_to: null,
      gate_hook: "none",
    };
    cols.splice(insertAt, 0, nextCol);
    this.openMenu = null;
    this.planningForWsId = null;
    this.runAction("Add column", "board.save_columns", { workspace_id: ws.id, columns: cols }, cx, () => {
      this.colDraft = { ...nextCol };
      this.colEditWsId = ws.id;
      this.colNameInput.set_value(nextCol.name);
      this.colApproveLabelInput.set_value("");
      this.colPlaybookInput.set_value("");
    });
  }

  saveColumnSettings(ws, cx) {
    if (!this.colDraft) return;
    const cols = [...(ws.columns ?? [])];
    const idx = cols.findIndex((c) => c.id === this.colDraft.id);
    if (idx < 0) {
      this.colDraft = null;
      this.colEditWsId = null;
      cx.notify();
      return;
    }
    const name = this.colNameInput.value().trim() || this.colDraft.name || this.colDraft.id;
    const playbook = this.colPlaybookInput.value().trim();
    const approveLabel = this.colDraft.kind === "gate" ? (this.colApproveLabelInput.value().trim() || null) : null;
    const gateHook = this.colDraft.kind === "gate" ? (this.colDraft.gate_hook || "none") : "none";
    cols[idx] = {
      ...this.colDraft,
      name,
      playbook,
      approve_label: approveLabel,
      gate_hook: gateHook,
    };
    this.runAction("Save column", "board.save_columns", { workspace_id: ws.id, columns: cols }, cx, () => {
      this.colDraft = null;
      this.colEditWsId = null;
    });
  }

  reorderEditingCol(ws, dir, cx) {
    if (!this.colDraft) return;
    const cols = ws.columns ?? [];
    const idx = cols.findIndex((c) => c.id === this.colDraft.id);
    const target = idx + dir;
    if (idx < 0 || target < 0 || target >= cols.length) return;
    const nextCols = reorderColumns(cols, idx, dir);
    this.runAction("Reorder column", "board.save_columns", { workspace_id: ws.id, columns: nextCols }, cx, () => {
      this.colDraft = { ...nextCols[target] };
    });
  }

  deleteEditingCol(ws, cx) {
    if (!this.colDraft) return;
    const cols = ws.columns ?? [];
    const idx = cols.findIndex((c) => c.id === this.colDraft.id);
    if (idx < 0) return;
    const res = removeColumnWithFallback(cols, ws.cards ?? [], idx);
    if (!res.removed) {
      this.toastError = true;
      this.toast = "Board requires at least 2 columns";
      cx.notify();
      return;
    }
    this.runAction("Delete column", "board.save_columns", { workspace_id: ws.id, columns: res.columns }, cx, () => {
      this.colDraft = null;
      this.colEditWsId = null;
    });
  }

  setupProject(dir, presetId, group, name, cx) {
    const args = { dir, preset: presetId || "simple", group: group || "Personal" };
    if (name && name.trim()) args.name = name.trim();
    this.runAction("Set up board", "board.init", args, cx, (res) => {
      this.detectCache.delete(dir);
      this.view = "board";
      this.showCustomFolder = false;
      this.obWorkflow = null;
      this.obWorkflowOpen = false;
      this.initDirInput.set_value("");
      this.initNameInput.set_value("");
      if (res?.workspace_id) {
        this.lastActiveSpaceId = (spaces() ?? []).find((sp) => sp.active)?.id ?? this.lastActiveSpaceId;
        this.pendingFocusWsId = res.workspace_id;
        setFocusContext({ kind: "ws", wsId: res.workspace_id });
      }
    });
  }

  openExistingProject(dir, existingWsId, cx) {
    this.lastActiveSpaceId = (spaces() ?? []).find((sp) => sp.active)?.id ?? this.lastActiveSpaceId;
    if (existingWsId) {
      this.pendingFocusWsId = existingWsId;
      setFocusContext({ kind: "ws", wsId: existingWsId });
      this.view = "board";
      cx.notify();
      return;
    }
    this.runAction("Open board", "board.register", { dir }, cx, (res) => {
      this.detectCache.delete(dir);
      this.view = "board";
      this.showCustomFolder = false;
      this.initDirInput.set_value("");
      if (res?.workspace_id) {
        this.lastActiveSpaceId = (spaces() ?? []).find((sp) => sp.active)?.id ?? this.lastActiveSpaceId;
        this.pendingFocusWsId = res.workspace_id;
        setFocusContext({ kind: "ws", wsId: res.workspace_id });
      }
    });
  }

  tryDemoBoard(cx) {
    this.runAction("Try demo board", "board.init_demo", {}, cx, () => {
      setFocusContext({ kind: "all" }, { followHerdr: false });
      this.view = "board";
    });
  }

  clearDemoBoard(cx) {
    this.openMenu = null;
    this.runAction("Clear demo", "board.clear_demo", {}, cx, () => {
      this.selectedCard = null;
      this.colDraft = null;
      this.planningForWsId = null;
    });
  }

  unregisterProject(ws, cx) {
    if (!ws?.id) return;
    this.runAction(`Remove ${ws.name}`, "board.unregister", { workspace_id: ws.id }, cx, () => {
      this.detectCache.delete(ws.root);
      if (this.selectedCard?.wsId === ws.id) this.selectedCard = null;
      if (this.colEditWsId === ws.id) {
        this.colDraft = null;
        this.colEditWsId = null;
      }
      if (this.planningForWsId === ws.id) this.planningForWsId = null;
      if (this.pendingFocusWsId === ws.id) this.pendingFocusWsId = null;
    });
  }

  focusLiveSession(session) {
    if (!session?.address) return;
    if (session.hasPane) run("pane.focus", { terminal: session.address });
    else run("terminal.peek", { terminal: session.address });
  }

  cardAgent(ws, card, col, liveAgents, liveTerms) {
    return resolveActiveCardAgent(card, liveAgents, liveTerms, {
      ws,
      spaces: this.liveCtx.spaces,
      soft: col?.kind !== "done",
      exclude: this.liveCtx.explicit,
    });
  }

  selectCard(ws, card, cx, { toggle = true } = {}) {
    const already = this.selectedCard?.wsId === ws.id && this.selectedCard?.cardId === card.id;
    if (already && toggle) {
      this.selectedCard = null;
    } else {
      this.selectedCard = { wsId: ws.id, cardId: card.id };
      this.colDraft = null;
      this.colEditWsId = null;
      this.planningForWsId = null;
      this.bounceForKey = null;
      this.runPickerForKey = null;
      this.linkPickerForKey = null;
      this.stagePickerOpen = false;
      this.revealSelected = true;
    }
    this.openMenu = null;
    cx.notify();
  }

  linkSessionToCard(ws, card, session, cx) {
    if (!ws || !card || !session?.address) return;
    this.linkPickerForKey = null;
    this.runAction(
      `Link ${session.title}`,
      "board.link_terminal",
      { workspace_id: ws.id, card_id: card.id, terminal: session.address },
      cx,
    );
  }

  promoteSessionToCard(session, workspaces, resolved, cx) {
    const targetWs =
      workspaces.find((w) => w.id === session.matchedWorkspaceId) ??
      resolved.singleWs ??
      resolved.list[0] ??
      workspaces[0];
    if (!targetWs) return;

    const cols = targetWs.columns ?? [];
    const targetCol =
      session.working || session.blocked
        ? cols.find((c) => c.kind === "active")?.id ?? cols.find((c) => c.kind === "queue")?.id ?? cols[0]?.id
        : cols.find((c) => c.kind === "queue")?.id ?? cols[0]?.id;

    this.busy = `Track ${session.title}`;
    cx.notify();
    cx.spawn(async (cx) => {
      const body = [
        `Tracked from live session ${session.address} (${session.tool || session.program || "Agent"})`,
        session.machine ? `Machine: ${session.machine}` : null,
      ]
        .filter(Boolean)
        .join("\n");
      const created = await act(
        "board.create_card",
        { workspace_id: targetWs.id, title: session.title || session.address, col: targetCol, body },
        cx,
      ).catch((e) => ({ ok: false, error: String(e) }));
      if (!created?.ok || !created.card_id) {
        this.busy = null;
        this.toastError = true;
        this.toast = created?.error ?? "Failed to create card from session";
        cx.notify();
        return;
      }

      const linked = await act(
        "board.link_terminal",
        { workspace_id: targetWs.id, card_id: created.card_id, terminal: session.address },
        cx,
      ).catch((e) => ({ ok: false, error: String(e) }));
      this.busy = null;
      this.toastError = !linked?.ok;
      this.toast = linked?.ok
        ? `Tracked as ${created.card_id} in ${targetWs.name}`
        : `Created ${created.card_id}, but link failed: ${linked?.error ?? "unknown error"}`;
      this.selectedCard = { wsId: targetWs.id, cardId: created.card_id };
      this.colDraft = null;
      this.colEditWsId = null;
      this.linkPickerForKey = null;
      cx.notify();
    });
  }

  render(cx) {
    this.consumeJump();
    const k = tokens();
    const s = surfaces(k);
    const d = this.data;
    const workspaces = d?.workspaces ?? [];
    const machine = d?.machine ?? null;
    const liveAgents = agents() ?? [];
    const liveTerms = terminals() ?? [];
    const liveSpaces = spaces() ?? [];

    this.syncHerdrSpace(workspaces);
    // Stable identity per board snapshot keeps resolveActiveCardAgent / buildWorkspaceGraph memo hits across renders.
    if (this.explicitFor !== workspaces || !this.explicitSet) {
      const next = new Set();
      for (const w of workspaces) {
        for (const c of w.cards ?? []) {
          for (const tr of c.tracks ?? []) if (tr?.terminal) next.add(tr.terminal);
          if (c.agent?.terminal) next.add(c.agent.terminal);
        }
      }
      this.explicitFor = workspaces;
      this.explicitSet = next;
    }
    const explicit = this.explicitSet;
    this.liveCtx = { spaces: liveSpaces, explicit };
    const resolved = this.resolveContext(workspaces);
    const needsQueue = buildNeedsQueue(d, resolved.ctx, liveAgents, liveTerms);
    const unlinkedSessions = findUnlinkedLiveSessions(workspaces, resolved.ctx, liveAgents, liveTerms, liveSpaces);
    const effectiveView = !workspaces.length ? "onboarding" : this.view;

    const activeOverlaps = resolved.list.flatMap((w) =>
      (w.overlaps ?? []).map((ov) => ({ ...ov, wsName: w.name })),
    );

    return v_flex()
      .id("fd-board")
      .size_full()
      .overflow_hidden()
      .bg(s.canvas)
      .text_color(k.fg)
      .when(effectiveView === "onboarding", (root) =>
        root.child(this.renderOnboarding(workspaces, k, s, cx)),
      )
      .when(effectiveView === "needs", (root) =>
        root
          .child(this.renderNeedsTopbar(workspaces, resolved, needsQueue, k, s, cx))
          .child(this.renderStatusBanner(k, s, cx))
          .child(this.renderNeedsBody(workspaces, needsQueue, k, s, cx)),
      )
      .when(effectiveView === "board", (root) =>
        root
          .child(this.renderBoardTopbar(workspaces, resolved, needsQueue, machine, activeOverlaps.length, k, s, cx))
          .child(this.renderStatusBanner(k, s, cx))
          .when(resolved.isMulti, (r) =>
            r.child(this.renderMultiBanner(resolved, workspaces, k, s)),
          )
          .when(activeOverlaps.length > 0, (r) =>
            r.child(this.renderOverlapBanner(activeOverlaps, k)),
          )
          .child(this.renderPipelineStrip(resolved, liveAgents, liveTerms, k, s, cx))
          .child(this.renderBoardBody(workspaces, resolved, liveAgents, liveTerms, unlinkedSessions, k, s, cx))
          .when(unlinkedSessions.length > 0 && this.viewMode !== "graph", (r) =>
            r.child(this.renderLiveSessionsTray(workspaces, resolved, unlinkedSessions, k, s, cx)),
          ),
      );
  }

  renderStatusBanner(k, s, cx) {
    if (!this.state.startsWith("error") && !this.toast) return div().flex_none();
    const isErr = this.state.startsWith("error") || this.toastError;
    return h_flex()
      .flex_none()
      .px(16)
      .py(6)
      .gap(8)
      .items_center()
      .bg(isErr ? alpha(k.error, 0.1) : alpha(k.done, 0.08))
      .border_b_1()
      .border_color(isErr ? alpha(k.error, 0.28) : s.lineSoft)
      .text_size(TEXT.xs)
      .child(Icon(isErr ? "alert" : "check", { size: 12, color: isErr ? k.error : k.success }))
      .child(div().flex_1().truncate().text_color(k.fg).child(this.toast || this.state))
      .when(this.state.startsWith("error"), (h) =>
        h.child(
          Button(
            "bd-start-hub",
            {
              label: "Start hub",
              icon: "play",
              variant: "secondary",
              size: "sm",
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
      .when(Boolean(this.toast), (h) =>
        h.child(
          Button(
            "bd-toast-close",
            {
              icon: "x",
              variant: "ghost",
              size: "icon-sm",
              onClick: (_e, cx) => {
                this.toast = null;
                this.toastError = false;
                cx.notify();
              },
            },
            k,
          ),
        ),
      );
  }

  renderOnboarding(workspaces, k, s, cx) {
    const hasExisting = workspaces.length > 0;
    const hasDemo = workspaces.some((w) => w.is_demo);
    const allLocals = localSpaces();
    const unregLocals = hasExisting
      ? allLocals.filter((sp) => !workspaces.some((w) => workspaceMatchesSpace(w, sp)))
      : allLocals;
    const activeSp = (spaces() ?? []).find((sp) => sp.active);
    const remotes = remoteSpacesByMachine();

    for (const sp of unregLocals) this.ensureDetection(sp.folder, cx);

    const activeLocal = activeSp && !spaceMachine(activeSp) ? unregLocals.find((sp) => sp.folder === activeSp.folder) : null;
    if (
      !this.obSelectedDir ||
      !unregLocals.some((sp) => sp.folder === this.obSelectedDir) ||
      (!this.obUserPicked && activeLocal && this.obSelectedDir !== activeLocal.folder)
    ) {
      this.obSelectedDir = activeLocal?.folder ?? unregLocals[0]?.folder ?? null;
    }

    const customDir = this.initDirInput.value().trim();
    if (customDir && (customDir.startsWith("/") || customDir.startsWith("~"))) {
      this.ensureDetection(customDir, cx);
    }

    const selSpace = unregLocals.find((sp) => sp.folder === this.obSelectedDir) ?? null;
    const targetDir = customDir || selSpace?.folder || null;
    const selReport = targetDir ? this.detectCache.get(targetDir) ?? null : null;
    const selExistingWs = selSpace ? workspaces.find((w) => workspaceMatchesSpace(w, selSpace)) : null;
    const selHasBoard = Boolean(selExistingWs || selReport?.has_board);
    const detectedWfId = selReport?.suggested_preset || "simple";
    const activeWfId = this.obWorkflow ?? detectedWfId;
    const activeWf = WORKFLOWS.find((w) => w.id === activeWfId) ?? WORKFLOWS[WORKFLOWS.length - 1];
    const activeGroup = this.obGroupOverride ?? selReport?.suggested_group ?? "Personal";
    const showFolderBox = hasExisting || unregLocals.length === 0 || this.showCustomFolder;

    return v_flex()
      .id("bd-onboarding")
      .flex_1()
      .w_full()
      .min_h(0)
      .items_center()
      .px(24)
      .py(36)
      .overflow_y_scrollbar()
      .child(
        v_flex()
          .flex_none()
          .w(600)
          .max_w(600)
          .gap(16)
          .child(
            h_flex()
              .flex_none()
              .items_start()
              .gap(12)
              .child(
                v_flex()
                  .flex_1()
                  .min_w(0)
                  .gap(4)
                  .child(
                    div()
                      .text_size(TEXT.xl)
                      .font_medium()
                      .child(hasExisting ? "Projects & Boards" : "Set up a board for a project"),
                  )
                  .child(
                    div()
                      .text_size(TEXT.base)
                      .text_color(k.muted)
                      .whitespace_normal()
                      .child(
                        hasExisting
                          ? "Open or remove registered boards, or add another local project folder."
                          : "Tasks live in a .flightdeck folder inside the project. Pick a Space on this Mac — we'll detect its workflow.",
                      ),
                  ),
              )
              .when(hasExisting, (h) =>
                h.child(
                  Button(
                    "bd-ob-back",
                    {
                      label: "Back to board",
                      variant: "ghost",
                      size: "sm",
                      onClick: (_e, cx) => {
                        this.view = "board";
                        cx.notify();
                      },
                    },
                    k,
                  ),
                ),
              ),
          )
          .when(Boolean(this.toast || this.state.startsWith("error")), (v) =>
            v.child(this.renderStatusBanner(k, s, cx)),
          )
          .when(hasExisting, (v) =>
            v.child(
              v_flex()
                .flex_none()
                .gap(6)
                .child(div().text_size(TEXT.xs).font_medium().text_color(k.dim).child("Registered boards"))
                .child(
                  v_flex()
                    .flex_none()
                    .gap(4)
                    .children(
                      workspaces.map((w) =>
                        h_flex()
                          .id(`bd-ob-reg-${w.id}`)
                          .flex_none()
                          .h(50)
                          .px(12)
                          .gap(10)
                          .items_center()
                          .rounded(8)
                          .bg(s.card)
                          .border_1()
                          .border_color(s.cardLine)
                          .child(SquareMark(workspaceColor(w), 8))
                          .child(
                            v_flex()
                              .flex_1()
                              .min_w(0)
                              .gap(2)
                              .child(
                                h_flex()
                                  .gap(6)
                                  .items_center()
                                  .child(div().text_size(TEXT.base).font_medium().truncate().child(w.name))
                                  .child(
                                    Tag(
                                      w.group || "Personal",
                                      { tone: (w.group || "").toLowerCase() === "company" ? "blue" : "teal" },
                                      k,
                                    ),
                                  )
                                  .when(Boolean(w.is_demo), (h) => h.child(Tag("Demo", {}, k)))
                                  .when(Boolean(w.remote_machine), (h) =>
                                    h.child(
                                      h_flex()
                                        .flex_none()
                                        .gap(4)
                                        .items_center()
                                        .child(Icon("server", { size: 11, color: k.dim }))
                                        .child(div().text_size(TEXT.xs).text_color(k.dim).child(w.remote_machine)),
                                    ),
                                  )
                                  .when(Boolean(w.remote_machine && w.remote_offline), (h) =>
                                    h.child(Tag("offline", {}, k)),
                                  ),
                              )
                              .child(div().text_size(TEXT.xs).text_color(k.dim).truncate().child(shortenPath(w.root))),
                          )
                          .child(
                            Button(
                              `bd-ob-reg-open-${w.id}`,
                              {
                                label: "Open",
                                variant: "secondary",
                                size: "sm",
                                onClick: (_e, cx) => this.openExistingProject(w.root, w.id, cx),
                              },
                              k,
                            ),
                          )
                          .child(
                            Button(
                              `bd-ob-reg-rm-${w.id}`,
                              {
                                icon: "trash",
                                variant: "danger",
                                size: "icon-sm",
                                tooltip: `Remove ${w.name} from Flightdeck (keeps files on disk)`,
                                disabled: Boolean(this.busy),
                                onClick: (_e, cx) => this.unregisterProject(w, cx),
                              },
                              k,
                            ),
                          ),
                      ),
                    ),
                ),
            ),
          )
          .when(unregLocals.length > 0, (v) =>
            v.child(
              v_flex()
                .flex_none()
                .gap(4)
                .when(hasExisting, (box) =>
                  box.child(div().text_size(TEXT.xs).font_medium().text_color(k.dim).child("Local Spaces without a board")),
                )
                .children(
                  unregLocals.map((sp, idx) => {
                    const selected = !customDir && sp.folder === this.obSelectedDir;
                    const report = this.detectCache.get(sp.folder);
                    const hasBoard = Boolean(report?.has_board);
                    const summary = report?.summary || (this.detectPending.has(sp.folder) ? "Detecting…" : "Local Space");

                    return h_flex()
                      .id(`bd-ob-sp-${idx}`)
                      .flex_none()
                      .h(52)
                      .px(12)
                      .gap(12)
                      .items_center()
                      .rounded(8)
                      .cursor_pointer()
                      .when(selected, (row) => row.bg(s.card).border_1().border_color(s.cardLine))
                      .when(!selected, (row) => row.border_1().border_color(alpha(s.canvas, 0)).hover((st) => st.bg(s.field)))
                      .on_click((_e, cx) => {
                        this.obSelectedDir = sp.folder;
                        this.obUserPicked = true;
                        this.obWorkflow = null;
                        this.obGroupOverride = null;
                        this.obWorkflowOpen = false;
                        this.initDirInput.set_value("");
                        this.ensureDetection(sp.folder, cx);
                        cx.notify();
                      })
                      .child(Dot(selected ? k.muted : k.dim, 6))
                      .child(
                        v_flex()
                          .flex_1()
                          .min_w(0)
                          .gap(2)
                          .child(div().text_size(TEXT.base).font_medium().truncate().child(sp.name || sp.folder))
                          .child(div().text_size(TEXT.xs).text_color(k.dim).truncate().child(shortenPath(sp.folder))),
                      )
                      .when(hasBoard, (row) =>
                        row
                          .child(Tag("Has board", { tone: "green" }, k))
                          .child(
                            Button(
                              `bd-ob-open-${idx}`,
                              {
                                label: "Open",
                                variant: "secondary",
                                size: "sm",
                                onClick: (_e, cx) => {
                                  cx.stop_propagation();
                                  this.openExistingProject(sp.folder, null, cx);
                                },
                              },
                              k,
                            ),
                          ),
                      )
                      .when(!hasBoard, (row) =>
                        row.child(div().flex_none().text_size(TEXT.xs).text_color(k.dim).child(summary)),
                      );
                  }),
                ),
            ),
          )
          .when(!hasExisting && !unregLocals.length, (v) =>
            v.child(
              v_flex()
                .flex_none()
                .p(16)
                .gap(4)
                .rounded(8)
                .bg(s.card)
                .border_1()
                .border_color(s.cardLine)
                .child(div().text_size(TEXT.base).font_medium().child("No local Herdr Spaces open yet"))
                .child(div().text_size(TEXT.xs).text_color(k.dim).child("Pick a local folder below or try the demo board")),
            ),
          )
          .when(Boolean(targetDir && !selHasBoard), (v) =>
            v.child(
              v_flex()
                .flex_none()
                .gap(4)
                .child(
                  h_flex()
                    .flex_none()
                    .h(28)
                    .gap(10)
                    .items_center()
                    .child(div().w(72).flex_none().text_size(TEXT.sm).text_color(k.dim).child("Workflow"))
                    .child(
                      h_flex()
                        .id("bd-ob-wf-toggle")
                        .gap(6)
                        .items_center()
                        .px(6)
                        .h(26)
                        .rounded(6)
                        .cursor_pointer()
                        .hover((st) => st.bg(s.field))
                        .on_click((_e, cx) => {
                          this.obWorkflowOpen = !this.obWorkflowOpen;
                          cx.notify();
                        })
                        .child(div().text_size(TEXT.sm).font_medium().text_color(k.fg).child(`${activeWf.name} · ${activeGroup}`))
                        .when(!this.obWorkflow && !this.obGroupOverride, (h) =>
                          h.child(div().text_size(TEXT.xs).text_color(k.dim).child("detected")),
                        )
                        .child(Icon(this.obWorkflowOpen ? "chevron-down" : "chevron-right", { size: 12, color: k.dim })),
                    ),
                )
                .when(this.obWorkflowOpen, (wbox) =>
                  wbox.child(
                    v_flex()
                      .flex_none()
                      .pl(82)
                      .pt(4)
                      .gap(2)
                      .children(
                        WORKFLOWS.map((wf) => {
                          const on = wf.id === activeWfId;
                          return h_flex()
                            .id(`bd-ob-wf-${wf.id}`)
                            .flex_none()
                            .px(10)
                            .py(8)
                            .gap(10)
                            .items_start()
                            .rounded(6)
                            .cursor_pointer()
                            .when(on, (r) => r.bg(alpha(k.done, 0.12)))
                            .when(!on, (r) => r.hover((st) => st.bg(s.field)))
                            .on_click((_e, cx) => {
                              this.obWorkflow = wf.id;
                              this.obWorkflowOpen = false;
                              cx.notify();
                            })
                            .child(this.renderRadio(on, k))
                            .child(
                              v_flex()
                                .flex_1()
                                .min_w(0)
                                .gap(1)
                                .child(div().text_size(TEXT.sm).font_medium().text_color(k.fg).child(wf.name))
                                .child(div().text_size(TEXT.xs).text_color(k.dim).whitespace_normal().child(wf.desc)),
                            );
                        }),
                      )
                      .child(
                        h_flex()
                          .pt(8)
                          .gap(8)
                          .items_center()
                          .child(div().text_size(TEXT.xs).text_color(k.dim).child("Group"))
                          .child(
                            Segmented(
                              "bd-ob-group",
                              [
                                { id: "Company", label: "Company", dot: s.company },
                                { id: "Personal", label: "Personal", dot: s.personal },
                              ],
                              activeGroup,
                              (gid, cx) => {
                                this.obGroupOverride = gid;
                                cx.notify();
                              },
                              k,
                            ),
                          ),
                      ),
                  ),
                ),
            ),
          )
          .when(showFolderBox, (v) =>
            v.child(
              v_flex()
                .flex_none()
                .p(12)
                .gap(8)
                .rounded(8)
                .bg(s.card)
                .border_1()
                .border_color(s.cardLine)
                .child(
                  h_flex()
                    .gap(8)
                    .items_center()
                    .child(div().flex_1().text_size(TEXT.xs).font_medium().text_color(k.dim).child("Add a local project folder"))
                    .when(Boolean(customDir && selReport?.summary), (h) =>
                      h.child(div().text_size(TEXT.xs).text_color(k.muted).child(selReport.summary)),
                    ),
                )
                .child(
                  h_flex()
                    .gap(8)
                    .items_center()
                    .child(fieldInput(this.initDirInput, k, s))
                    .child(
                      Button(
                        "bd-ob-pick-folder",
                        {
                          label: "Browse…",
                          icon: "folder",
                          variant: "secondary",
                          size: "md",
                          onClick: (_e, cx) => {
                            cx.spawn(async (cx) => {
                              try {
                                const picked = await pickFolder({ prompt: "Choose project folder" });
                                if (picked) {
                                  this.initDirInput.set_value(picked);
                                  this.obWorkflow = null;
                                  this.obGroupOverride = null;
                                  this.ensureDetection(picked, cx);
                                  cx.notify();
                                }
                              } catch {}
                            });
                          },
                        },
                        k,
                      ),
                    ),
                )
                .child(
                  h_flex()
                    .gap(8)
                    .items_center()
                    .child(fieldInput(this.initNameInput, k, s))
                    .when(Boolean(customDir && selReport?.has_board), (h) =>
                      h.child(
                        Button(
                          "bd-ob-custom-open",
                          {
                            label: "Open existing",
                            variant: "secondary",
                            size: "md",
                            disabled: Boolean(this.busy),
                            onClick: (_e, cx) => this.openExistingProject(customDir, null, cx),
                          },
                          k,
                        ),
                      ),
                    )
                    .child(
                      Button(
                        "bd-ob-custom-setup",
                        {
                          label: this.busy === "Set up board" ? "Setting up…" : "Set up board",
                          icon: "sparkles",
                          variant: "primary",
                          size: "md",
                          disabled: !customDir || Boolean(this.busy),
                          onClick: (_e, cx) => {
                            const dir = this.initDirInput.value().trim();
                            if (!dir) return;
                            const rep = this.detectCache.get(dir);
                            this.setupProject(
                              dir,
                              this.obWorkflow ?? rep?.suggested_preset ?? "simple",
                              this.obGroupOverride ?? rep?.suggested_group ?? "Personal",
                              this.initNameInput.value(),
                              cx,
                            );
                          },
                        },
                        k,
                      ),
                    ),
                ),
            ),
          )
          .child(
            h_flex()
              .flex_none()
              .gap(8)
              .items_center()
              .when(Boolean(!customDir && selSpace && selHasBoard), (h) =>
                h.child(
                  Button(
                    "bd-ob-cta-open",
                    {
                      label: `Open ${selSpace.name || "project"} board`,
                      variant: "primary",
                      onClick: (_e, cx) => this.openExistingProject(selSpace.folder, selExistingWs?.id ?? null, cx),
                    },
                    k,
                  ),
                ),
              )
              .when(Boolean(!customDir && selSpace && !selHasBoard), (h) =>
                h.child(
                  Button(
                    "bd-ob-cta-setup",
                    {
                      label: this.busy === "Set up board" ? "Setting up…" : `Set up board for ${selSpace.name || "project"}`,
                      icon: "sparkles",
                      variant: "primary",
                      disabled: Boolean(this.busy),
                      onClick: (_e, cx) => this.setupProject(selSpace.folder, activeWfId, activeGroup, null, cx),
                    },
                    k,
                  ),
                ),
              )
              .when(!hasDemo, (h) =>
                h.child(
                  Button(
                    "bd-ob-demo",
                    {
                      label: this.busy === "Try demo board" ? "Loading demo…" : "Try demo board",
                      variant: "secondary",
                      disabled: Boolean(this.busy),
                      onClick: (_e, cx) => this.tryDemoBoard(cx),
                    },
                    k,
                  ),
                ),
              )
              .child(div().flex_1())
              .when(!hasExisting && unregLocals.length > 0, (h) =>
                h.child(
                  Button(
                    "bd-ob-custom-toggle",
                    {
                      label: this.showCustomFolder ? "Hide folder input" : "Use another folder…",
                      icon: "folder",
                      variant: "ghost",
                      onClick: (_e, cx) => {
                        this.showCustomFolder = !this.showCustomFolder;
                        cx.notify();
                      },
                    },
                    k,
                  ),
                ),
              ),
          )
          .when(remotes.length > 0, (v) => {
            const selectedMachine =
              this.bridgeMachine && remotes.some(([m]) => m === this.bridgeMachine)
                ? this.bridgeMachine
                : remotes[0][0];
            const remoteSpaceOpts = remoteSpacesForMachine(selectedMachine);
            const canBridge = Boolean(
              selectedMachine &&
                this.bridgeWsIdInput.value().trim() &&
                this.bridgeRootInput.value().trim() &&
                !this.busy,
            );
            return v.child(
              v_flex()
                .flex_none()
                .pt(12)
                .gap(8)
                .border_t_1()
                .border_color(s.lineSoft)
                .children(
                  remotes.map(([mach, names]) =>
                    h_flex()
                      .flex_none()
                      .gap(8)
                      .items_center()
                      .child(Icon("server", { size: 13, color: k.dim }))
                      .child(
                        div()
                          .flex_1()
                          .text_size(TEXT.xs)
                          .text_color(k.dim)
                          .whitespace_normal()
                          .child(`${mach} · ${names.join(", ")}`),
                      ),
                  ),
                )
                .child(
                  h_flex()
                    .id("bd-ob-bridge-toggle")
                    .flex_none()
                    .h(28)
                    .px(8)
                    .gap(6)
                    .items_center()
                    .rounded(6)
                    .cursor_pointer()
                    .hover((st) => st.bg(s.field))
                    .on_click((_e, cx) => {
                      this.bridgeRemoteOpen = !this.bridgeRemoteOpen;
                      if (!this.bridgeMachine) this.bridgeMachine = selectedMachine;
                      cx.notify();
                    })
                    .child(Icon(this.bridgeRemoteOpen ? "chevron-down" : "chevron-right", { size: 12, color: k.dim }))
                    .child(Icon("link", { size: 12, color: k.muted }))
                    .child(div().text_size(TEXT.sm).font_medium().text_color(k.fg).child("Bridge remote board"))
                    .child(div().flex_1())
                    .child(div().text_size(TEXT.xs).text_color(k.dim).child(selectedMachine)),
                )
                .when(this.bridgeRemoteOpen, (box) =>
                  box.child(
                    v_flex()
                      .flex_none()
                      .p(12)
                      .gap(8)
                      .rounded(8)
                      .bg(s.card)
                      .border_1()
                      .border_color(s.cardLine)
                      .when(remotes.length > 1, (b) =>
                        b.child(
                          h_flex()
                            .flex_none()
                            .gap(6)
                            .items_center()
                            .flex_wrap()
                            .child(div().text_size(TEXT.xs).text_color(k.dim).child("Machine"))
                            .children(
                              remotes.map(([mach]) => {
                                const on = mach === selectedMachine;
                                return h_flex()
                                  .id(`bd-ob-bridge-mach-${mach}`)
                                  .h(22)
                                  .px(8)
                                  .gap(4)
                                  .items_center()
                                  .rounded(4)
                                  .cursor_pointer()
                                  .bg(on ? k.raised : s.field)
                                  .text_size(TEXT.xs)
                                  .text_color(on ? k.fg : k.dim)
                                  .on_click((_e, cx) => {
                                    this.bridgeMachine = mach;
                                    cx.notify();
                                  })
                                  .child(Icon("server", { size: 11, color: on ? k.fg : k.dim }))
                                  .child(div().child(mach));
                              }),
                            ),
                        ),
                      )
                      .when(remoteSpaceOpts.length > 0, (b) =>
                        b.child(
                          h_flex()
                            .flex_none()
                            .gap(4)
                            .items_center()
                            .flex_wrap()
                            .child(div().text_size(TEXT.xs).text_color(k.dim).child("Spaces:"))
                            .children(
                              remoteSpaceOpts.map((sp, sidx) =>
                                h_flex()
                                  .id(`bd-ob-bridge-sp-${sidx}`)
                                  .h(22)
                                  .px(7)
                                  .items_center()
                                  .rounded(4)
                                  .cursor_pointer()
                                  .bg(s.field)
                                  .text_size(TEXT.xs)
                                  .text_color(k.muted)
                                  .hover((st) => st.bg(k.hover).text_color(k.fg))
                                  .tooltip(sp.folder || sp.name)
                                  .on_click((_e, cx) => {
                                    const slug = String(sp.name || "")
                                      .trim()
                                      .toLowerCase()
                                      .replace(/[^a-z0-9_-]+/g, "-")
                                      .replace(/^-+|-+$/g, "");
                                    if (slug) this.bridgeWsIdInput.set_value(slug);
                                    if (sp.folder) this.bridgeRootInput.set_value(sp.folder);
                                    cx.notify();
                                  })
                                  .child(sp.name),
                              ),
                            ),
                        ),
                      )
                      .child(
                        h_flex()
                          .flex_none()
                          .gap(8)
                          .items_center()
                          .child(fieldInput(this.bridgeWsIdInput, k, s))
                          .child(fieldInput(this.bridgeLocalIdInput, k, s)),
                      )
                      .child(
                        h_flex()
                          .flex_none()
                          .gap(8)
                          .items_center()
                          .child(fieldInput(this.bridgeRootInput, k, s))
                          .child(
                            Button(
                              "bd-ob-bridge-submit",
                              {
                                label: this.busy?.startsWith("Bridge") ? "Bridging…" : "Bridge board",
                                icon: "link",
                                variant: "primary",
                                size: "md",
                                disabled: !canBridge,
                                onClick: (_e, cx) => this.bridgeRemoteProject(selectedMachine, cx),
                              },
                              k,
                            ),
                          ),
                      ),
                  ),
                ),
            );
          }),
      );
  }

  renderBoardTopbar(workspaces, resolved, needsQueue, machine, overlapCount, k, s, cx) {
    const meta = this.contextMeta(resolved, workspaces, k, s);
    const { ctx, singleWs, list, isMulti } = resolved;
    const scopes = singleWs?.scopes ?? [];
    const firstQueueId = isMulti
      ? "queue"
      : (singleWs?.columns?.find((c) => c.kind === "queue")?.id ?? singleWs?.columns?.[0]?.id ?? "queue");

    let quickFilter = null;
    if (!isMulti && scopes.length >= 2) {
      quickFilter = Segmented(
        "bd-quick-scope",
        [{ id: "all", label: "All" }, ...scopes.map((sc) => ({ id: sc, label: compactScope(sc) || sc, tooltip: sc }))],
        this.selectedScope,
        (id, cx) => {
          this.selectedScope = id;
          cx.notify();
        },
        k,
      );
    } else if (ctx.kind === "group" && list.length > 0) {
      quickFilter = Segmented(
        "bd-quick-group",
        [
          { id: `group:${ctx.group}`, label: `All ${ctx.group}` },
          ...list.map((w) => ({ id: `ws:${w.id}`, label: w.name, square: workspaceColor(w) })),
        ],
        `group:${ctx.group}`,
        (id, cx) => {
          if (id.startsWith("ws:")) this.applyContext({ kind: "ws", wsId: id.slice(3) }, cx);
          else this.applyContext({ kind: "group", group: ctx.group }, cx);
        },
        k,
      );
    } else if (ctx.kind === "all" && workspaces.length > 1) {
      const groups = groupWorkspaces(workspaces).map(([g]) => g);
      quickFilter = Segmented(
        "bd-quick-all",
        [
          { id: "all", label: `All (${workspaces.length})` },
          ...groups.map((g) => ({
            id: `group:${g}`,
            label: g,
            dot: g.toLowerCase() === "company" ? s.company : s.personal,
          })),
        ],
        "all",
        (id, cx) => {
          if (id === "all") this.applyContext({ kind: "all" }, cx);
          else if (id.startsWith("group:")) this.applyContext({ kind: "group", group: id.slice(6) }, cx);
        },
        k,
      );
    }

    const ctxTrigger = h_flex()
      .id("bd-ctx-switcher")
      .flex_none()
      .h(30)
      .pl(10)
      .pr(8)
      .gap(8)
      .items_center()
      .rounded(8)
      .bg(this.openMenu === "ctx" ? k.raised : s.field)
      .cursor_pointer()
      .hover((st) => st.bg(k.raised))
      .child(SquareMark(meta.dot, 8))
      .when(Boolean(meta.group), (h) =>
        h
          .child(div().text_size(TEXT.xs).font_medium().text_color(k.dim).child(meta.group))
          .child(div().text_size(TEXT.xs).text_color(k.border).child("/")),
      )
      .child(div().text_size(TEXT.base).font_medium().text_color(k.fg).child(meta.title))
      .when(!isMulti && checkoutMachines(singleWs).length > 1, (h) =>
        h
          .child(Icon(singleWs.sync_mode === "hybrid" ? "refresh-cw" : "server", { size: 12, color: k.dim }))
          .child(div().text_size(TEXT.xs).text_color(k.dim).child(`${checkoutMachines(singleWs).length} Macs`)),
      )
      .when(!isMulti && checkoutMachines(singleWs).length <= 1 && Boolean(singleWs?.remote_machine), (h) =>
        h
          .child(Icon("server", { size: 12, color: singleWs.remote_offline ? k.dim : k.muted }))
          .child(div().text_size(TEXT.xs).text_color(k.dim).child(singleWs.remote_machine))
          .when(Boolean(singleWs.remote_offline), (h2) => h2.child(Tag("Offline", {}, k))),
      )
      .child(Icon("chevron-down", { size: 12, color: k.dim }));

    const moreTrigger = h_flex()
      .id("bd-more-menu")
      .flex_none()
      .size(28)
      .items_center()
      .justify_center()
      .rounded(6)
      .cursor_pointer()
      .bg(this.openMenu === "more" ? k.raised : alpha(s.canvas, 0))
      .hover((st) => st.bg(s.field))
      .tooltip("More actions")
      .child(Icon("more-horizontal", { size: 14, color: this.openMenu === "more" ? k.fg : k.muted }));

    return h_flex()
      .flex_none()
      .h(48)
      .px(16)
      .gap(10)
      .items_center()
      .border_b_1()
      .border_color(s.line)
      .bg(s.canvas)
      .child(
        Popover.new("bd-ctx-popover")
          .anchor("top_left")
          .open(this.openMenu === "ctx")
          .on_open_change((open, cx) => {
            this.openMenu = open ? "ctx" : (this.openMenu === "ctx" ? null : this.openMenu);
            cx.notify();
          })
          .trigger(ctxTrigger)
          .content(this.openMenu === "ctx" ? this.renderContextMenuContent(workspaces, resolved, needsQueue, k, s, cx) : div()),
      )
      .when(Boolean(quickFilter), (h) => h.child(quickFilter))
      .child(div().flex_1())
      .child(
        Button(
          "bd-go-needs",
          {
            label: "Needs you",
            icon: "inbox",
            variant: "ghost",
            badge: needsQueue.counts.total,
            tooltip: `Review queue (${needsQueue.counts.total} in current focus)`,
            onClick: (_e, cx) => {
              this.view = "needs";
              this.openMenu = null;
              cx.notify();
            },
          },
          k,
        ),
      )
      .child(
        Button(
          "bd-new-task",
          {
            label: "New task",
            icon: "plus",
            variant: "primary",
            onClick: (_e, cx) => this.openComposer(firstQueueId, resolved, cx),
          },
          k,
        ),
      )
      .child(
        Popover.new("bd-more-popover")
          .anchor("top_right")
          .open(this.openMenu === "more")
          .on_open_change((open, cx) => {
            this.openMenu = open ? "more" : (this.openMenu === "more" ? null : this.openMenu);
            cx.notify();
          })
          .trigger(moreTrigger)
          .content(this.openMenu === "more" ? this.renderMoreMenuContent(workspaces, resolved, machine, overlapCount, k, s, cx) : div()),
      );
  }

  renderContextMenuContent(workspaces, resolved, needsQueue, k, s, cx) {
    const { ctx, followHerdr } = resolved;
    const grouped = groupWorkspaces(workspaces);
    const hasDemo = workspaces.some((w) => w.is_demo);
    const segActive = ctx.kind === "all" ? "all" : ctx.kind === "group" ? `group:${ctx.group}` : "";

    const segItems = [
      { id: "all", label: `All (${workspaces.length})`, flex1: true },
      ...grouped.map(([g]) => ({
        id: `group:${g}`,
        label: g,
        dot: g.toLowerCase() === "company" ? s.company : s.personal,
        flex1: true,
      })),
    ];

    return v_flex()
      .flex_none()
      .mt(4)
      .w(300)
      .p(6)
      .gap(2)
      .rounded(10)
      .bg(k.surface)
      .border_1()
      .border_color(k.border)
      .child(
        div()
          .p(2)
          .child(
            Segmented(
              "bd-ctx-seg",
              segItems,
              segActive,
              (id, cx) => {
                if (id === "all") this.applyContext({ kind: "all" }, cx);
                else if (id.startsWith("group:")) this.applyContext({ kind: "group", group: id.slice(6) }, cx);
              },
              k,
              { fullWidth: true },
            ),
          ),
      )
      .child(
        h_flex()
          .id("bd-ctx-follow")
          .h(30)
          .px(8)
          .gap(8)
          .items_center()
          .rounded(6)
          .cursor_pointer()
          .hover((st) => st.bg(k.hover))
          .on_click((_e, cx) => {
            const next = !followHerdr;
            setFollowHerdr(next);
            if (next) {
              const activeSp = (spaces() ?? []).find((sp) => sp.active);
              const matched = activeSp ? workspaces.find((w) => workspaceMatchesSpace(w, activeSp)) : null;
              if (matched) setFocusContext({ kind: "ws", wsId: matched.id }, { followHerdr: true });
            }
            cx.notify();
          })
          .child(Icon("link", { size: 12, color: k.dim }))
          .child(div().flex_1().text_size(TEXT.sm).text_color(k.muted).child("Follow active Herdr Space"))
          .child(
            h_flex()
              .w(26)
              .h(15)
              .p(2)
              .rounded(8)
              .items_center()
              .when(followHerdr, (sw) =>
                sw.justify_end().bg(alpha(k.done, 0.28)).border_1().border_color(alpha(k.done, 0.6)),
              )
              .when(!followHerdr, (sw) =>
                sw.bg(k.raised).border_1().border_color(k.border),
              )
              .child(div().size(9).rounded(4).bg(followHerdr ? k.done : k.dim)),
          ),
      )
      .children(
        grouped.flatMap(([groupName, list]) => {
          const gColor = groupName.toLowerCase() === "company" ? s.company : s.personal;
          const isGrp = ctx.kind === "group" && ctx.group.toLowerCase() === groupName.toLowerCase();
          const gNeeds = needsQueue.counts.byGroup[groupName] ?? 0;

          return [
            div().h(1).my(4).bg(s.lineSoft),
            h_flex()
              .id(`bd-ctx-grp-${groupName}`)
              .px(8)
              .py(4)
              .gap(6)
              .items_center()
              .rounded(4)
              .cursor_pointer()
              .hover((st) => st.bg(s.field))
              .on_click((_e, cx) => this.applyContext({ kind: "group", group: groupName }, cx))
              .child(Dot(gColor, 6))
              .child(
                div()
                  .text_size(TEXT.xs)
                  .font_medium()
                  .text_color(isGrp ? k.fg : k.muted)
                  .child(groupName),
              )
              .child(div().text_size(TEXT.xs).text_color(k.dim).child(`· ${list.length}`))
              .child(div().flex_1())
              .when(gNeeds > 0, (h) => h.child(div().text_size(TEXT.xs).text_color(k.dim).child(`${gNeeds} need you`)))
              .when(isGrp, (h) => h.child(Icon("check", { size: 12, color: k.done })))
              .when(!isGrp, (h) => h.child(div().text_size(TEXT.xs).text_color(k.dim).child("view all"))),
            ...list.map((w) => {
              const active = ctx.kind === "ws" && ctx.wsId === w.id;
              const wn = needsQueue.counts.byWorkspace[w.id] ?? 0;
              const isRemote = Boolean(w.remote_machine);
              const multi = checkoutMachines(w).length > 1;
              const subtitle = multi ? checkoutMachines(w).map((m) => m.label).join(" · ") : isRemote ? w.remote_machine : "";
              const hybrid = w.sync_mode === "hybrid";
              return h_flex()
                .id(`bd-ctx-ws-${w.id}`)
                .min_h(subtitle ? 40 : 32)
                .py(subtitle ? 4 : 0)
                .px(8)
                .gap(8)
                .items_center()
                .rounded(6)
                .cursor_pointer()
                .when(active, (r) => r.bg(alpha(k.fg, 0.07)))
                .hover((st) => st.bg(k.hover))
                .on_click((_e, cx) => this.applyContext({ kind: "ws", wsId: w.id }, cx))
                .child(SquareMark(workspaceColor(w), 8))
                .child(
                  v_flex()
                    .flex_1()
                    .min_w(0)
                    .gap(1)
                    .child(div().truncate().text_size(TEXT.sm).text_color(k.fg).child(w.name))
                    .when(Boolean(subtitle), (v) =>
                      v.child(
                        h_flex()
                          .gap(4)
                          .items_center()
                          .child(Icon(hybrid ? "refresh-cw" : "server", { size: 10, color: k.dim }))
                          .child(div().truncate().text_size(TEXT.xs).text_color(k.dim).child(subtitle)),
                      ),
                    ),
                )
                .when(Boolean(w.is_demo), (h) => h.child(Tag("Demo", {}, k)))
                .when(Boolean(isRemote && w.remote_offline), (h) => h.child(Tag("Offline", {}, k)))
                .when(wn > 0, (h) => h.child(Badge(wn, { soft: !active }, k)))
                .when(active, (h) => h.child(Icon("check", { size: 12, color: k.done })));
            }),
          ];
        }),
      )
      .child(div().h(1).my(4).bg(s.lineSoft))
      .child(
        h_flex()
          .id("bd-ctx-add-project")
          .h(30)
          .px(8)
          .gap(8)
          .items_center()
          .rounded(6)
          .cursor_pointer()
          .hover((st) => st.bg(k.hover))
          .on_click((_e, cx) => {
            this.view = "onboarding";
            this.openMenu = null;
            cx.notify();
          })
          .child(Icon("plus", { size: 12, color: k.muted }))
          .child(div().text_size(TEXT.sm).text_color(k.fg).child("Add / manage projects…")),
      )
      .when(hasDemo, (v) =>
        v.child(
          h_flex()
            .id("bd-ctx-clear-demo")
            .h(30)
            .px(8)
            .gap(8)
            .items_center()
            .rounded(6)
            .cursor_pointer()
            .hover((st) => st.bg(alpha(k.error, 0.12)))
            .on_click((_e, cx) => this.clearDemoBoard(cx))
            .child(Icon("trash", { size: 12, color: k.error }))
            .child(div().text_size(TEXT.sm).text_color(k.error).child("Exit demo board")),
        ),
      );
  }

  patchProject(ws, patch, label, cx) {
    if (!ws?.id) return;
    this.runAction(label, "board.patch_project", { workspace_id: ws.id, patch, actor: "human" }, cx);
  }

  renderAutopilotSettings(ws, machine, k, s) {
    const mode = orchestrationModeOf(ws);
    const meta = modeMeta(mode);
    const localId = machine?.machine_id || null;
    const machineItems = this.runMachineChoices(ws).map((m) => ({
      id: m.id === "local" ? (localId || "local") : m.id,
      label: m.label,
      tooltip: m.tooltip,
    }));
    const activeMachine = ws.autopilot_machine || localId || "local";
    const workerCounts = [2, 3, 4, 6];
    const activeWorkers = String(ws.autopilot_workers ?? machine?.max_swarms ?? 3);
    const activeTool = ws.autopilot_tool || "claude";
    const row = (label, control) =>
      h_flex()
        .flex_none()
        .min_h(32)
        .px(8)
        .gap(8)
        .items_center()
        .child(div().w(56).flex_none().text_size(TEXT.xs).text_color(k.dim).child(label))
        .child(div().flex_1().min_w(0).child(control));
    const modePicker = v_flex()
      .flex_none()
      .px(8)
      .pt(4)
      .pb(4)
      .gap(4)
      .child(
        Segmented(
          "bd-mode",
          MODE_IDS.map((id) => ({ id, label: modeMeta(id).label, tooltip: modeMeta(id).hint, flex1: true })),
          mode,
          (id, cx) => {
            if (id !== mode) this.setMode(ws, id, cx);
          },
          k,
          { fullWidth: true },
        ),
      )
      .child(div().text_size(TEXT.xs).text_color(k.dim).child(meta.hint));
    if (mode === "observer") return v_flex().flex_none().pb(4).child(modePicker);
    return v_flex()
      .flex_none()
      .gap(2)
      .pb(4)
      .child(modePicker)
      .when(mode === "coordinator", (v) => v.child(this.renderCoordinatorRow(ws, k, s)))
      .when(machineItems.length > 1, (v) =>
        v.child(
          row(
            "Runs on",
            Segmented(
              "bd-ap-machine",
              machineItems,
              machineItems.some((m) => m.id === activeMachine) ? activeMachine : machineItems[0]?.id,
              (id, cx) => this.patchProject(ws, { autopilot_machine: id === "local" ? null : id }, "Set autopilot machine", cx),
              k,
              { fullWidth: true },
            ),
          ),
        ),
      )
      .child(
        row(
          "Workers",
          Segmented(
            "bd-ap-workers",
            workerCounts.map((n) => ({ id: String(n), label: String(n), flex1: true })),
            activeWorkers,
            (id, cx) => this.patchProject(ws, { autopilot_workers: Number(id) }, "Set autopilot workers", cx),
            k,
            { fullWidth: true },
          ),
        ),
      )
      .child(
        row(
          "Tool",
          Segmented(
            "bd-ap-tool",
            [
              { id: "agy", label: "agy", flex1: true },
              { id: "claude", label: "Claude", flex1: true },
              { id: "codex", label: "Codex", flex1: true },
            ],
            activeTool,
            (id, cx) => this.patchProject(ws, { autopilot_tool: id }, "Set autopilot tool", cx),
            k,
            { fullWidth: true },
          ),
        ),
      )
      .child(
        h_flex()
          .id("bd-more-autopilot-tick")
          .h(32)
          .px(8)
          .gap(8)
          .items_center()
          .rounded(6)
          .cursor_pointer()
          .hover((st) => st.bg(k.hover))
          .tooltip(`Dispatch ready tasks now on ${machineItems.find((m) => m.id === activeMachine)?.label || "This Mac"}`)
          .on_click((_e, cx) => this.runAutopilotTick(ws, cx))
          .child(Icon("play", { size: 12, color: k.muted }))
          .child(div().flex_1().text_size(TEXT.sm).text_color(k.fg).child("Run now")),
      );
  }

  renderCoordinatorRow(ws, k, s) {
    const addr = ws.coordinator_terminal || null;
    const liveAgents = agents() ?? [];
    const liveTerms = terminals() ?? [];
    const live = isTerminalLive(addr, liveAgents, liveTerms);
    const sessions = this.coordAttachOpen ? workspaceLiveSessions(ws, liveAgents, liveTerms, spaces() ?? []) : [];
    return v_flex()
      .flex_none()
      .gap(2)
      .child(
        h_flex()
          .flex_none()
          .min_h(32)
          .px(8)
          .gap(8)
          .items_center()
          .child(div().w(56).flex_none().text_size(TEXT.xs).text_color(k.dim).child("Lead"))
          .child(
            addr
              ? h_flex()
                  .id("bd-coord-term")
                  .flex_1()
                  .min_w(0)
                  .gap(6)
                  .items_center()
                  .cursor_pointer()
                  .tooltip(live ? `Focus ${addr}` : `${addr} is not live`)
                  .on_click(() => this.focusTerminal(addr))
                  .child(Dot(live ? k.success : k.dim, 6))
                  .child(Mono(addr, { color: live ? k.fg : k.muted }, k))
                  .when(!live, (h) => h.child(div().text_size(TEXT.xs).text_color(k.dim).child("offline")))
              : div().flex_1().text_size(TEXT.sm).text_color(k.dim).child("Not attached"),
          ),
      )
      .child(
        h_flex()
          .flex_none()
          .px(8)
          .pb(4)
          .gap(6)
          .items_center()
          .child(
            Button(
              "bd-coord-spawn",
              {
                label: "Start Claude lead",
                icon: "play",
                variant: "secondary",
                size: "sm",
                disabled: Boolean(this.busy),
                tooltip: "Open a Claude session briefed as this board's coordinator",
                onClick: (_e, cx) => this.spawnCoordinator(ws, cx),
              },
              k,
            ),
          )
          .child(
            Button(
              "bd-coord-attach",
              {
                label: "Attach live…",
                icon: "link",
                variant: "ghost",
                size: "sm",
                onClick: (_e, cx) => {
                  this.coordAttachOpen = !this.coordAttachOpen;
                  cx.notify();
                },
              },
              k,
            ),
          ),
      )
      .when(this.coordAttachOpen, (v) =>
        v.child(
          v_flex()
            .flex_none()
            .mx(8)
            .mb(4)
            .gap(2)
            .when(!sessions.length, (l) =>
              l.child(div().py(4).text_size(TEXT.xs).text_color(k.dim).child("No live sessions in this project")),
            )
            .children(
              sessions.slice(0, 6).map((sess, idx) =>
                h_flex()
                  .id(`bd-coord-pick-${idx}`)
                  .min_h(28)
                  .px(8)
                  .gap(8)
                  .items_center()
                  .rounded(6)
                  .cursor_pointer()
                  .when(sess.address === addr, (r) => r.bg(s.field))
                  .hover((st) => st.bg(s.field))
                  .on_click((_e, cx) => this.setMode(ws, "coordinator", cx, { coordinator_terminal: sess.address }))
                  .child(Dot(sess.status === "working" ? k.working : k.success, 6))
                  .child(div().flex_1().min_w(0).truncate().text_size(TEXT.xs).text_color(k.fg).child(sess.title))
                  .child(Mono(sess.address, { color: k.dim }, k)),
              ),
            ),
        ),
      );
  }

  renderMoreMenuContent(workspaces, resolved, machine, overlapCount, k, s, cx) {
    const { singleWs, isMulti } = resolved;
    const hasDemo = workspaces.some((w) => w.is_demo);
    const machineName = machine?.machine_id || "This Mac";
    const slots = machine?.max_swarms ?? 3;
    const heavyLocked = Boolean(machine?.heavy_locked);
    const planTargetWs = singleWs ?? resolved.list[0] ?? null;

    return v_flex()
      .flex_none()
      .mt(4)
      .w(296)
      .p(6)
      .gap(2)
      .rounded(10)
      .bg(k.surface)
      .border_1()
      .border_color(k.border)
      .when(!isMulti && Boolean(singleWs), (v) =>
        v
          .child(this.renderAutopilotSettings(singleWs, machine, k, s))
          .when(Boolean(singleWs.gh_repo), (v2) =>
            v2.child(
              h_flex()
                .id("bd-more-sync-gh")
                .h(30)
                .px(8)
                .gap(8)
                .items_center()
                .rounded(6)
                .cursor_pointer()
                .hover((st) => st.bg(k.hover))
                .tooltip(`Sync issues from ${singleWs.gh_repo}`)
                .on_click((_e, cx) => this.syncGitHub(singleWs, cx))
                .child(Icon("refresh-cw", { size: 12, color: k.muted }))
                .child(div().flex_1().truncate().text_size(TEXT.sm).text_color(k.fg).child("Sync GitHub Issues")),
            ),
          ),
      )
      .when(Boolean(planTargetWs), (v) =>
        v.child(
          h_flex()
            .id("bd-more-plan-split")
            .h(30)
            .px(8)
            .gap(8)
            .items_center()
            .rounded(6)
            .cursor_pointer()
            .hover((st) => st.bg(k.hover))
            .on_click((_e, cx) => this.openPlanner(planTargetWs, cx))
            .child(Icon("layers", { size: 12, color: k.muted }))
            .child(div().flex_1().text_size(TEXT.sm).text_color(k.fg).child("Plan / Split tasks…")),
        ),
      )
      .when((!isMulti && Boolean(singleWs)) || Boolean(planTargetWs), (v) => v.child(div().h(1).my(4).bg(s.lineSoft)))
      .when(!isMulti && Boolean(singleWs), (v) =>
        v.child(
          h_flex()
            .id("bd-more-add-col")
            .h(30)
            .px(8)
            .gap(8)
            .items_center()
            .rounded(6)
            .cursor_pointer()
            .hover((st) => st.bg(k.hover))
            .on_click((_e, cx) => this.addColumn(singleWs, cx))
            .child(Icon("plus", { size: 12, color: k.muted }))
            .child(div().text_size(TEXT.sm).text_color(k.fg).child(`Add column to ${singleWs.name}`)),
        ),
      )
      .child(
        h_flex()
          .id("bd-more-overlaps")
          .h(30)
          .px(8)
          .gap(8)
          .items_center()
          .rounded(6)
          .cursor_pointer()
          .hover((st) => st.bg(k.hover))
          .on_click((_e, cx) => {
            this.openMenu = null;
            const targetWs = singleWs ?? resolved.list[0];
            if (targetWs) {
              this.runAction("Check file overlaps", "board.scan_overlaps", { workspace_id: targetWs.id }, cx);
            }
          })
          .child(Icon("refresh-cw", { size: 12, color: overlapCount > 0 ? k.working : k.muted }))
          .child(div().flex_1().text_size(TEXT.sm).text_color(k.fg).child("Check file overlaps"))
          .when(overlapCount > 0, (h) => h.child(Tag(`${overlapCount}`, { tone: "amber" }, k))),
      )
      .child(div().h(1).my(4).bg(s.lineSoft))
      .child(
        h_flex()
          .id("bd-more-add-project")
          .h(30)
          .px(8)
          .gap(8)
          .items_center()
          .rounded(6)
          .cursor_pointer()
          .hover((st) => st.bg(k.hover))
          .on_click((_e, cx) => {
            this.view = "onboarding";
            this.openMenu = null;
            cx.notify();
          })
          .child(Icon("plus", { size: 12, color: k.muted }))
          .child(div().text_size(TEXT.sm).text_color(k.fg).child("Add / manage projects…")),
      )
      .when(hasDemo, (v) =>
        v.child(
          h_flex()
            .id("bd-more-clear-demo")
            .h(30)
            .px(8)
            .gap(8)
            .items_center()
            .rounded(6)
            .cursor_pointer()
            .hover((st) => st.bg(alpha(k.error, 0.12)))
            .on_click((_e, cx) => this.clearDemoBoard(cx))
            .child(Icon("trash", { size: 12, color: k.error }))
            .child(div().text_size(TEXT.sm).text_color(k.error).child("Clear demo board")),
        ),
      )
      .child(div().h(1).my(4).bg(s.lineSoft))
      .child(
        h_flex()
          .h(28)
          .px(8)
          .gap(8)
          .items_center()
          .child(Icon("server", { size: 12, color: heavyLocked ? k.working : k.dim }))
          .child(div().flex_1().truncate().text_size(TEXT.xs).text_color(k.dim).child(machineName))
          .child(
            div()
              .text_size(TEXT.xs)
              .text_color(heavyLocked ? k.working : k.dim)
              .child(heavyLocked ? "heavy lock" : `${slots} slots`),
          ),
      );
  }

  renderMultiBanner(resolved, workspaces, k, s) {
    const meta = this.contextMeta(resolved, workspaces, k, s);
    return h_flex()
      .flex_none()
      .h(30)
      .px(16)
      .gap(8)
      .items_center()
      .border_b_1()
      .border_color(s.lineSoft)
      .bg(alpha(k.fg, 0.012))
      .child(Dot(meta.dot, 6))
      .child(
        div()
          .flex_1()
          .truncate()
          .text_size(TEXT.xs)
          .text_color(k.dim)
          .child(`Unified view · ${meta.sub} · 4 standard stages, pick a project for its own columns`),
      );
  }

  renderOverlapBanner(overlaps, k) {
    return h_flex()
      .flex_none()
      .px(16)
      .py(6)
      .gap(8)
      .items_center()
      .flex_wrap()
      .bg(alpha(k.working, 0.08))
      .border_b_1()
      .border_color(alpha(k.working, 0.25))
      .child(Icon("alert", { size: 12, color: k.working }))
      .child(div().text_size(TEXT.xs).font_medium().text_color(k.working).child("File overlaps:"))
      .children(
        overlaps.slice(0, 4).map((ov) =>
          Tag(`${ov.repo}:${ov.file} (${(ov.cards ?? []).join(" ↔ ")})`, { tone: "amber" }, k),
        ),
      );
  }

  computeLanes(resolved) {
    const c = this.lanesCache;
    if (c && c.resolved === resolved && c.scope === this.selectedScope) return c.lanes;
    const lanes = this.computeLanesUncached(resolved);
    this.lanesCache = { resolved, scope: this.selectedScope, lanes };
    return lanes;
  }

  computeLanesUncached(resolved) {
    const { isMulti, singleWs, list } = resolved;
    if (!isMulti && singleWs) {
      const visibleCards = filterBoardCards(singleWs.cards ?? [], this.selectedScope);
      const overlapSet = new Set((singleWs.overlaps ?? []).flatMap((o) => o.cards ?? []));
      return (singleWs.columns ?? []).map((col) => ({
        lane: col,
        entries: visibleCards
          .filter((c) => c.col === col.id)
          .map((card) => ({ ws: singleWs, card, col, hasOverlap: overlapSet.has(card.id) })),
      }));
    }
    return CANONICAL_LANES.map((lane) => {
      const entries = [];
      for (const ws of list) {
        const colById = new Map((ws.columns ?? []).map((c) => [c.id, c]));
        const overlapSet = new Set((ws.overlaps ?? []).flatMap((o) => o.cards ?? []));
        for (const card of ws.cards ?? []) {
          const col = colById.get(card.col) ?? { id: card.col, name: card.col, kind: "queue" };
          if (col.kind === lane.kind) entries.push({ ws, card, col, hasOverlap: overlapSet.has(card.id) });
        }
      }
      return { lane, entries };
    });
  }

  selectedEntryIn(list) {
    if (!this.selectedCard) return null;
    const ws = list.find((w) => w.id === this.selectedCard.wsId);
    const card = ws?.cards?.find((c) => c.id === this.selectedCard.cardId) ?? null;
    return ws && card ? { ws, card } : null;
  }

  cardState(card, col, liveAgent, hasOverlap = false) {
    if (col?.kind === "done") return null;
    const hold = (typeof card.hold_reason === "string" ? card.hold_reason.trim() : card.hold_reason) || null;
    const pending = countPendingDecisions(card);
    if (hold && pending === 0) return { label: "Held", tone: "red", kind: "held" };
    if (card.stale_evidence) return { label: "Stale", tone: "amber", kind: "stale" };
    if (pending > 0) return { label: "Decision", tone: "blue", kind: "decision" };
    if (col?.kind === "gate" && !(liveAgent?.live && liveAgent.working)) return { label: "Gate", tone: "blue", kind: "gate" };
    if (hasOverlap) return { label: "Overlap", tone: "amber", kind: "overlap" };
    return null;
  }

  agentStatusWord(agent) {
    if (agent.blocked) return "needs you";
    if (agent.working) return "working";
    if (agent.status === "done") return agent.since ? `done ${ageText(agent.since)}` : "done";
    return agent.live ? "idle" : "linked";
  }

  agentMachineLabel(ws, agent) {
    if (agent.machine) return agent.machine;
    return (ws.checkouts ?? []).length > 1 ? "This Mac" : null;
  }

  renderPipelineStrip(resolved, liveAgents, liveTerms, k, s, cx) {
    const { isMulti, singleWs, list } = resolved;
    const lanes = this.computeLanes(resolved);
    if (this.stageFilter && !lanes.some((l) => l.lane.id === this.stageFilter)) this.stageFilter = null;
    const sel = this.selectedEntryIn(list);
    let selLaneId = null;
    if (sel) {
      const selCol = (sel.ws.columns ?? []).find((c) => c.id === sel.card.col);
      selLaneId = isMulti ? (CANONICAL_LANES.find((l) => l.kind === (selCol?.kind ?? "queue"))?.id ?? null) : sel.card.col;
    }
    const badge = !isMulti && singleWs ? wsSyncBadge(singleWs) : null;
    const mode = !isMulti && singleWs ? orchestrationModeOf(singleWs) : "observer";

    const stages = [];
    lanes.forEach(({ lane, entries }, idx) => {
      if (idx > 0) {
        stages.push(div().flex_none().text_size(TEXT.xs).text_color(k.dim).child("→"));
      }
      const active = this.stageFilter === lane.id;
      const isSel = selLaneId === lane.id;
      const count = entries.length;
      stages.push(
        h_flex()
          .id(`bd-pipe-${lane.id}`)
          .flex_none()
          .h(24)
          .px(8)
          .gap(6)
          .items_center()
          .rounded(6)
          .border_1()
          .border_color(isSel ? s.focus : alpha(k.fg, 0))
          .cursor_pointer()
          .when(active, (e) => e.bg(k.raised))
          .when(!active, (e) => e.hover((st) => st.bg(s.field)))
          .tooltip(active ? `${lane.name} · ${count}, click to show all stages` : `${lane.name} · ${count}, click to show only this stage`)
          .on_click((_e, cx) => {
            this.stageFilter = this.stageFilter === lane.id ? null : lane.id;
            cx.notify();
          })
          .child(Dot(kindColor(lane.kind, k), 6))
          .child(div().max_w(128).truncate().text_size(TEXT.sm).text_color(active || isSel ? k.fg : k.muted).child(lane.name))
          .child(Mono(String(count), { color: count ? k.muted : k.dim }, k))
          .when(isSel, (e) => e.child(Chip(sel.card.id, { color: k.fg }, k))),
      );
    });

    return h_flex()
      .flex_none()
      .h(36)
      .px(16)
      .gap(12)
      .items_center()
      .border_b_1()
      .border_color(s.lineSoft)
      .bg(s.canvas)
      .child(
        h_flex()
          .id("bd-pipeline")
          .flex_1()
          .min_w(0)
          .h_full()
          .gap(4)
          .items_center()
          .overflow_x_scrollbar()
          .children(stages),
      )
      .when(Boolean(this.stageFilter), (h) =>
        h.child(
          Button(
            "bd-pipe-clear",
            {
              label: "All stages",
              icon: "x",
              variant: "ghost",
              size: "sm",
              tooltip: "Clear stage filter",
              onClick: (_e, cx) => {
                this.stageFilter = null;
                cx.notify();
              },
            },
            k,
          ),
        ),
      )
      .when(mode !== "observer", (h) => {
        const live = mode === "autopilot" || isTerminalLive(singleWs.coordinator_terminal, liveAgents, liveTerms);
        const workers = singleWs.autopilot_workers ?? this.data?.machine?.max_swarms ?? null;
        const label = mode === "autopilot" && workers ? `${modeMeta(mode).label} · ${workers}` : modeMeta(mode).label;
        return h.child(
          h_flex()
            .id("bd-mode-pill")
            .flex_none()
            .h(24)
            .px(8)
            .gap(6)
            .items_center()
            .rounded(6)
            .cursor_pointer()
            .hover((st) => st.bg(s.field))
            .tooltip(
              mode === "coordinator"
                ? `${modeMeta(mode).hint}. Lead ${singleWs.coordinator_terminal || "not attached"}`
                : `${modeMeta(mode).hint}. ${singleWs.autopilot_tool || "claude"} workers`,
            )
            .on_click((_e, cx) => {
              this.openMenu = "more";
              cx.notify();
            })
            .child(Dot(live ? k.success : k.working, 6))
            .child(div().text_size(TEXT.xs).text_color(k.muted).child(label)),
        );
      })
      .when(Boolean(badge) && badge?.kind === "hybrid", (h) =>
        h.child(
          h_flex()
            .id("bd-sync-state")
            .flex_none()
            .h(24)
            .px(8)
            .gap(6)
            .items_center()
            .rounded(6)
            .cursor_pointer()
            .hover((st) => st.bg(s.field))
            .tooltip(
              [
                badge.detail ? `State repo ${badge.detail}` : "State repo",
                singleWs.sync_state?.last_sync_ms ? `Last sync ${ageText(singleWs.sync_state.last_sync_ms)} ago` : null,
                "Click to sync now",
              ]
                .filter(Boolean)
                .join("\n"),
            )
            .on_click((_e, cx) => this.syncBoardState(singleWs, cx))
            .child(Dot(badge.tone === "red" ? k.error : badge.tone === "green" ? k.success : k.dim, 6))
            .child(div().text_size(TEXT.xs).text_color(badge.tone === "red" ? k.error : k.muted).child(this.busy === "Sync state" ? "Syncing" : badge.label))
            .child(Icon("refresh-cw", { size: 12, color: k.dim })),
        ),
      )
      .when(Boolean(badge) && badge?.kind === "remote", (h) =>
        h.child(
          h_flex()
            .id("bd-remote-chip")
            .flex_none()
            .gap(6)
            .items_center()
            .tooltip(badge.label === "Offline" ? `${badge.detail} is offline, showing last known state` : `Board lives on ${badge.detail}`)
            .child(Icon("server", { size: 12, color: badge.tone === "red" ? k.error : k.dim }))
            .child(div().text_size(TEXT.xs).text_color(badge.tone === "red" ? k.error : k.dim).child(badge.label === "Offline" ? `${badge.detail} offline` : badge.detail)),
        ),
      )
      .child(
        Segmented(
          "bd-view-mode",
          [
            { id: "board", label: "Board", tooltip: "Columns by stage" },
            { id: "list", label: "List", tooltip: "Rows grouped by stage" },
            { id: "graph", label: "Graph", tooltip: "Lead, cards and live workers as a tree" },
          ],
          this.viewMode,
          (id, cx) => {
            this.viewMode = id;
            cx.notify();
          },
          k,
        ),
      );
  }

  syncBoardState(ws, cx) {
    if (!ws?.id || this.busy) return;
    this.runAction("Sync state", "board.sync_state", { workspace_id: ws.id }, cx, (res) => {
      if (!res?.note) {
        const r = res?.report ?? res ?? {};
        const pulled = Number(r.pulled) || 0;
        const pushed = Number(r.pushed) || 0;
        this.toast = `Synced ${ws.name}: ${pulled} pulled, ${pushed} pushed`;
      }
    });
  }

  renderBoardBody(workspaces, resolved, liveAgents, liveTerms, unlinkedSessions, k, s, cx) {
    const { isMulti, singleWs, list } = resolved;

    let selectedEntry = null;
    if (this.selectedCard) {
      selectedEntry = this.selectedEntryIn(list);
      if (!selectedEntry && (!this.pendingFocusWsId || this.pendingFocusWsId !== this.selectedCard.wsId)) this.selectedCard = null;
    }

    const editingCol =
      !isMulti && singleWs && this.colDraft && this.colEditWsId === singleWs.id
        ? (singleWs.columns ?? []).find((c) => c.id === this.colDraft.id)
        : null;
    if (!editingCol && this.colDraft) {
      this.colDraft = null;
      this.colEditWsId = null;
    }

    const planningWs = this.planningForWsId
      ? (list.find((w) => w.id === this.planningForWsId) ??
        workspaces.find((w) => w.id === this.planningForWsId) ??
        null)
      : null;
    if (!planningWs && this.planningForWsId) this.planningForWsId = null;

    const allLanes = this.computeLanes(resolved);
    const lanes = this.stageFilter ? allLanes.filter((l) => l.lane.id === this.stageFilter) : allLanes;

    if (this.revealSelected && selectedEntry && this.viewMode === "board" && this.lanesScroll) {
      const idx = lanes.findIndex(({ entries }) =>
        entries.some((e) => e.ws.id === selectedEntry.ws.id && e.card.id === selectedEntry.card.id),
      );
      if (idx >= 0) {
        try {
          this.lanesScroll.scroll_to_item(idx);
        } catch {}
      }
      this.revealSelected = false;
    }

    let lanesRow = h_flex()
      .id("bd-lanes")
      .flex_1()
      .min_w(0)
      .h_full()
      .min_h(0)
      .items_stretch()
      .p(12)
      .gap(8)
      .overflow_x_scrollbar();
    if (this.lanesScroll) lanesRow = lanesRow.track_scroll(this.lanesScroll);

    const main =
      this.viewMode === "graph"
        ? this.renderGraphView(workspaces, resolved, liveAgents, liveTerms, k, s, cx)
        : this.viewMode === "list"
        ? this.renderListView(lanes, resolved, liveAgents, liveTerms, k, s, cx)
        : lanesRow.children(lanes.map(({ lane, entries }) => this.renderLane(lane, entries, resolved, liveAgents, liveTerms, k, s, cx)));

    return h_flex()
      .flex_1()
      .min_h(0)
      .items_stretch()
      .overflow_hidden()
      .child(main)
      .when(Boolean(editingCol), (row) =>
        row.child(this.renderColumnSettings(singleWs, k, s, cx)),
      )
      .when(!editingCol && Boolean(planningWs), (row) =>
        row.child(this.renderBatchPlanner(planningWs, k, s, cx)),
      )
      .when(!editingCol && !planningWs && Boolean(selectedEntry), (row) =>
        row.child(this.renderCardInspector(selectedEntry.ws, selectedEntry.card, liveAgents, liveTerms, unlinkedSessions, k, s, cx)),
      );
  }

  graphHandlers(ws, workspaces, resolved, selectedCardId) {
    return {
      selectedCardId,
      onSelectCard: (card, cx) => this.selectCard(ws, card, cx),
      onFocus: (node) => this.focusLiveSession(node),
      onPeek: (node) => node?.address && run("terminal.peek", { terminal: node.address }),
      onLink: (card, node, cx) => this.linkSessionToCard(ws, card, { address: node.address, title: node.name }, cx),
      onTrack: (node, cx) =>
        this.promoteSessionToCard({ ...node, title: node.name, matchedWorkspaceId: ws.id }, workspaces, resolved, cx),
      onLeadSettings: (cx) => {
        this.openMenu = "more";
        cx.notify();
      },
      onToggleShowAll: (cx) => {
        this.graphShowAll = !this.graphShowAll;
        cx.notify();
      },
      onToggleDone: (cx) => {
        this.graphHideDone = !this.graphHideDone;
        cx.notify();
      },
      onToggleQueued: (cx) => {
        this.graphQueuedOpen = !this.graphQueuedOpen;
        cx.notify();
      },
      onToggleDoneRail: (cx) => {
        this.graphDoneOpen = !this.graphDoneOpen;
        cx.notify();
      },
    };
  }

  renderGraphView(workspaces, resolved, liveAgents, liveTerms, k, s, cx) {
    const { isMulti, list } = resolved;
    const opts = { showAllCards: this.graphShowAll, hideDone: this.graphHideDone, explicit: this.liveCtx.explicit };
    const ui = (ws) => ({
      idPrefix: `bd-graph-${ws.id}`,
      showAllCards: this.graphShowAll,
      hideDone: this.graphHideDone,
      queuedOpen: this.graphQueuedOpen,
      doneOpen: this.graphDoneOpen,
      embedded: isMulti,
    });
    const selFor = (ws) => (this.selectedCard?.wsId === ws.id ? this.selectedCard.cardId : null);
    const graphFor = (ws) => buildWorkspaceGraph(ws, liveAgents, liveTerms, this.liveCtx.spaces, opts);

    if (!isMulti && list[0]) {
      const ws = list[0];
      return WorkspaceGraph(graphFor(ws), this.graphHandlers(ws, workspaces, resolved, selFor(ws)), ui(ws), k, s);
    }
    return v_flex()
      .id("bd-graph-multi")
      .flex_1()
      .min_w(0)
      .h_full()
      .min_h(0)
      .overflow_y_scrollbar()
      .children(
        list.map((ws) =>
          v_flex()
            .id(`bd-graph-sec-${ws.id}`)
            .flex_none()
            .pt(8)
            .child(
              h_flex()
                .flex_none()
                .h(24)
                .px(12)
                .gap(8)
                .items_center()
                .child(SquareMark(workspaceColor(ws), 7))
                .child(div().text_size(TEXT.sm).font_medium().text_color(k.muted).child(ws.name || ws.id)),
            )
            .child(WorkspaceGraph(graphFor(ws), this.graphHandlers(ws, workspaces, resolved, selFor(ws)), ui(ws), k, s)),
        ),
      );
  }

  renderListView(lanes, resolved, liveAgents, liveTerms, k, s, cx) {
    const { isMulti } = resolved;
    return v_flex()
      .id("bd-list")
      .flex_1()
      .min_w(0)
      .h_full()
      .min_h(0)
      .px(16)
      .pt(12)
      .pb(24)
      .gap(20)
      .overflow_y_scrollbar()
      .children(
        lanes.map(({ lane, entries }) =>
          v_flex()
            .id(`bd-list-sec-${lane.id}`)
            .flex_none()
            .gap(6)
            .child(
              h_flex()
                .flex_none()
                .h(24)
                .px(4)
                .gap(8)
                .items_center()
                .child(Dot(kindColor(lane.kind, k), 6))
                .child(div().text_size(TEXT.sm).font_medium().text_color(k.muted).child(lane.name))
                .child(Mono(String(entries.length), {}, k))
                .child(div().flex_1())
                .when(lane.kind === "queue", (h) =>
                  h.child(
                    Button(
                      `bd-list-plus-${lane.id}`,
                      {
                        icon: "plus",
                        variant: "ghost",
                        size: "icon-sm",
                        tooltip: "New task here",
                        onClick: (_e, cx) => this.openComposer(lane.id, resolved, cx),
                      },
                      k,
                    ),
                  ),
                ),
            )
            .when(this.composeColId === lane.id, (v) => v.child(this.renderInlineComposer(resolved.list, isMulti, k, s, cx)))
            .child(
              v_flex()
                .flex_none()
                .rounded(8)
                .bg(s.card)
                .border_1()
                .border_color(s.cardLine)
                .overflow_hidden()
                .when(entries.length === 0, (v) =>
                  v.child(h_flex().h(36).px(12).items_center().text_size(TEXT.sm).text_color(k.dim).child("No tasks")),
                )
                .children(entries.map((entry, idx) => this.renderListRow(entry, idx === entries.length - 1, isMulti, liveAgents, liveTerms, k, s, cx))),
            ),
        ),
      );
  }

  renderListRow(entry, isLast, isMulti, liveAgents, liveTerms, k, s, cx) {
    const { ws, card, col, hasOverlap } = entry;
    const selected = Boolean(this.selectedCard && this.selectedCard.wsId === ws.id && this.selectedCard.cardId === card.id);
    const pres = formatCardPresentation(card);
    const isDone = col.kind === "done";
    const liveAgent = this.cardAgent(ws, card, col, liveAgents, liveTerms);
    const state = this.cardState(card, col, liveAgent, hasOverlap);
    const machineLabel = liveAgent ? this.agentMachineLabel(ws, liveAgent) : null;

    return h_flex()
      .id(`bd-row-${ws.id}-${card.id}`)
      .flex_none()
      .h(38)
      .px(12)
      .gap(12)
      .items_center()
      .when(!isLast, (r) => r.border_b_1().border_color(s.lineSoft))
      .bg(selected ? s.cardSel : alpha(k.fg, 0))
      .cursor_pointer()
      .hover((st) => st.bg(selected ? s.cardSel : s.cardHover))
      .on_click((_e, cx) => this.selectCard(ws, card, cx))
      .child(div().w(56).flex_none().child(Mono(card.id, { color: k.dim }, k)))
      .child(div().w(48).flex_none().when(Boolean(pres.issue), (d) => d.child(Chip(pres.issue, {}, k))))
      .when(isMulti, (r) => r.child(SquareMark(workspaceColor(ws), 7)))
      .child(div().flex_1().min_w(0).truncate().text_size(TEXT.base).text_color(isDone ? k.dim : k.fg).child(pres.cleanTitle))
      .child(
        h_flex()
          .w(120)
          .flex_none()
          .gap(4)
          .justify_end()
          .children(pres.scopes.slice(0, 2).map((sc) => Chip(sc.short, { mono: false }, k)))
          .when(pres.scopes.length > 2, (h) => h.child(Mono(`+${pres.scopes.length - 2}`, {}, k))),
      )
      .child(
        h_flex()
          .w(200)
          .flex_none()
          .gap(6)
          .items_center()
          .when(Boolean(liveAgent), (h) =>
            h
              .child(Dot(liveAgent.blocked ? k.error : liveAgent.working ? k.working : k.dim, 6))
              .child(div().min_w(0).truncate().text_size(TEXT.sm).text_color(k.muted).child(liveAgent.name))
              .when(Boolean(machineLabel), (h2) => h2.child(div().flex_none().text_size(TEXT.xs).text_color(k.dim).child(machineLabel))),
          ),
      )
      .child(
        h_flex()
          .w(72)
          .flex_none()
          .justify_end()
          .when(Boolean(state), (h) => h.child(Tag(state.label, { tone: state.tone }, k))),
      );
  }

  renderLiveSessionsTray(workspaces, resolved, unlinkedSessions, k, s, cx) {
    const blockedCount = unlinkedSessions.filter((x) => x.blocked || x.subBlockedCount > 0).length;
    const workingCount = unlinkedSessions.filter((x) => x.working || x.subWorkingCount > 0).length;

    return v_flex()
      .id("bd-sessions-tray")
      .flex_none()
      .w_full()
      .border_t_1()
      .border_color(s.line)
      .bg(s.canvas)
      .child(
        h_flex()
          .id("bd-sessions-tray-toggle")
          .flex_none()
          .h(34)
          .px(16)
          .gap(8)
          .items_center()
          .cursor_pointer()
          .hover((st) => st.bg(s.field))
          .tooltip("Ad-hoc Herdr sessions not linked to a board card")
          .on_click((_e, cx) => {
            this.sessionsTrayOpen = !this.sessionsTrayOpen;
            cx.notify();
          })
          .child(Icon(this.sessionsTrayOpen ? "chevron-down" : "chevron-right", { size: 12, color: k.dim }))
          .child(Icon("layers", { size: 12, color: k.muted }))
          .child(div().text_size(TEXT.xs).font_medium().text_color(k.muted).child("Live sessions (not on board)"))
          .child(div().text_size(TEXT.xs).text_color(k.dim).child(String(unlinkedSessions.length)))
          .when(blockedCount > 0, (h) =>
            h.child(div().text_size(TEXT.xs).font_medium().text_color(k.error).child(`· ${blockedCount} needs you`)),
          )
          .when(workingCount > 0, (h) =>
            h.child(div().text_size(TEXT.xs).text_color(k.working).child(`· ${workingCount} working`)),
          )
          .child(div().flex_1())
          .child(div().text_size(TEXT.xs).text_color(k.dim).child(this.sessionsTrayOpen ? "Hide" : "Show")),
      )
      .when(this.sessionsTrayOpen, (tray) =>
        tray.child(
          v_flex()
            .id("bd-sessions-tray-list")
            .flex_none()
            .max_h(220)
            .px(16)
            .pb(10)
            .pt(4)
            .gap(6)
            .overflow_y_scrollbar()
            .children(
              unlinkedSessions.map((sess, idx) => {
                const expanded = this.expandedSessionAddrs.has(sess.address);
                const dotColor = sess.blocked
                  ? k.error
                  : sess.working
                    ? k.working
                    : sess.status === "done"
                      ? k.success
                      : k.dim;
                const metaText = [sess.spaceName, sess.tool, sess.machine].filter(Boolean).join(" · ");
                return v_flex()
                  .id(`bd-adhoc-${idx}`)
                  .flex_none()
                  .rounded(8)
                  .bg(s.card)
                  .border_1()
                  .border_color(s.lineSoft)
                  .px(10)
                  .py(6)
                  .gap(6)
                  .child(
                    h_flex()
                      .flex_none()
                      .gap(8)
                      .items_center()
                      .child(Dot(dotColor, 6, sess.status === "idle"))
                      .child(div().truncate().text_size(TEXT.sm).font_medium().text_color(k.fg).child(sess.title))
                      .when(sess.subCount > 0, (h) =>
                        h.child(
                          div()
                            .id(`bd-adhoc-subs-${idx}`)
                            .flex_none()
                            .px(6)
                            .py(1)
                            .rounded(4)
                            .bg(sess.subBlockedCount > 0 ? alpha(k.error, 0.14) : s.field)
                            .text_size(TEXT.xs)
                            .text_color(sess.subBlockedCount > 0 ? k.error : k.muted)
                            .cursor_pointer()
                            .tooltip("Toggle sub-sessions")
                            .on_click((_e, cx) => {
                              if (expanded) this.expandedSessionAddrs.delete(sess.address);
                              else this.expandedSessionAddrs.add(sess.address);
                              cx.notify();
                            })
                            .child(`${expanded ? "▾" : "▸"} ${sess.subCount} sub`),
                        ),
                      )
                      .child(div().flex_1().min_w(0).truncate().text_size(TEXT.xs).text_color(k.dim).child(metaText))
                      .child(
                        Button(
                          `bd-adhoc-peek-${idx}`,
                          {
                            label: "Peek",
                            icon: "terminal",
                            variant: "ghost",
                            size: "sm",
                            tooltip: `Open session ${sess.address}`,
                            onClick: () => this.focusLiveSession(sess),
                          },
                          k,
                        ),
                      )
                      .child(
                        Button(
                          `bd-adhoc-track-${idx}`,
                          {
                            label: "Track as task",
                            icon: "plus",
                            variant: "secondary",
                            size: "sm",
                            disabled: Boolean(this.busy),
                            tooltip: `Create a board card in ${sess.matchedWorkspaceName || resolved.singleWs?.name || "workspace"} and link this session`,
                            onClick: (_e, cx) => this.promoteSessionToCard(sess, workspaces, resolved, cx),
                          },
                          k,
                        ),
                      ),
                  )
                  .when(expanded && sess.subSessions.length > 0, (box) =>
                    box.child(
                      v_flex()
                        .flex_none()
                        .ml(10)
                        .pl(10)
                        .gap(2)
                        .border_l_1()
                        .border_color(s.lineSoft)
                        .children(
                          sess.subSessions.map((sub, sidx) => {
                            const subColor = sub.blocked
                              ? k.error
                              : sub.working
                                ? k.working
                                : sub.status === "done"
                                  ? k.success
                                  : k.dim;
                            return h_flex()
                              .id(`bd-adhoc-sub-${idx}-${sidx}`)
                              .min_h(26)
                              .pl((Math.max(1, sub.depth) - 1) * 10)
                              .gap(8)
                              .items_center()
                              .child(Dot(subColor, 5, sub.status === "idle"))
                              .child(div().truncate().text_size(TEXT.xs).font_medium().text_color(k.fg).child(sub.title))
                              .child(
                                div()
                                  .flex_1()
                                  .min_w(0)
                                  .truncate()
                                  .text_size(TEXT.xs)
                                  .text_color(k.dim)
                                  .child([sub.tool, sub.machine].filter(Boolean).join(" · ")),
                              )
                              .when(sub.blocked, (r) => r.child(Tag("Needs you", { tone: "red" }, k)))
                              .child(
                                Button(
                                  `bd-adhoc-sub-peek-${idx}-${sidx}`,
                                  {
                                    label: "Peek",
                                    variant: "ghost",
                                    size: "sm",
                                    tooltip: `Peek sub-session ${sub.address}`,
                                    onClick: () => run("terminal.peek", { terminal: sub.address }),
                                  },
                                  k,
                                ),
                              );
                          }),
                        ),
                    ),
                  );
              }),
            ),
        ),
      );
  }

  renderLane(lane, entries, resolved, liveAgents, liveTerms, k, s, cx) {
    const { isMulti, singleWs, list } = resolved;
    const isComposing = this.composeColId === lane.id;

    return v_flex()
      .id(`bd-lane-${lane.id}`)
      .w(248)
      .flex_none()
      .h_full()
      .min_h(0)
      .rounded(10)
      .bg(s.lane)
      .overflow_hidden()
      .child(
        h_flex()
          .flex_none()
          .h(36)
          .pl(12)
          .pr(6)
          .gap(8)
          .items_center()
          .child(Dot(kindColor(lane.kind, k), 6))
          .child(div().truncate().text_size(TEXT.sm).font_medium().text_color(k.muted).child(lane.name))
          .child(Mono(String(entries.length), {}, k))
          .child(div().flex_1())
          .when(lane.kind === "queue", (h) =>
            h.child(
              Button(
                `bd-lane-plus-${lane.id}`,
                {
                  icon: "plus",
                  variant: "ghost",
                  size: "icon-sm",
                  tooltip: "New task here",
                  onClick: (_e, cx) => this.openComposer(lane.id, resolved, cx),
                },
                k,
              ),
            ),
          )
          .when(!isMulti && Boolean(singleWs), (h) =>
            h.child(
              Button(
                `bd-lane-more-${lane.id}`,
                {
                  icon: "more-horizontal",
                  variant: "ghost",
                  size: "icon-sm",
                  tooltip: "Column settings",
                  onClick: (_e, cx) => this.openColSettings(singleWs, lane.id, cx),
                },
                k,
              ),
            ),
          ),
      )
      .child(
        v_flex()
          .id(`bd-lane-body-${lane.id}`)
          .flex_1()
          .w_full()
          .min_h(0)
          .px(8)
          .pb(8)
          .gap(8)
          .overflow_y_scrollbar()
          .when(isComposing, (v) => v.child(this.renderInlineComposer(list, isMulti, k, s, cx)))
          .children(
            entries.map((entry) =>
              this.renderCard(entry, lane.name, isMulti, liveAgents, liveTerms, k, s, cx),
            ),
          )
          .when(!entries.length && !isComposing, (v) =>
            v.child(
              div()
                .flex_none()
                .px(8)
                .py(20)
                .text_center()
                .text_size(TEXT.xs)
                .text_color(k.dim)
                .child(lane.kind === "queue" ? "No tasks, press + to add one" : "Empty"),
            ),
          ),
      );
  }

  renderInlineComposer(list, isMulti, k, s, cx) {
    const activeWsId = this.composeWsId && list.some((w) => w.id === this.composeWsId) ? this.composeWsId : list[0]?.id;
    return v_flex()
      .flex_none()
      .p(10)
      .gap(8)
      .rounded(8)
      .bg(s.card)
      .border_1()
      .border_color(s.focus)
      .when(isMulti && list.length > 1, (v) =>
        v.child(
          h_flex()
            .gap(4)
            .items_center()
            .flex_wrap()
            .child(div().text_size(TEXT.xs).text_color(k.dim).child("Project:"))
            .children(
              list.map((w) => {
                const on = w.id === activeWsId;
                return h_flex()
                  .id(`bd-cmp-ws-${w.id}`)
                  .h(20)
                  .px(6)
                  .gap(4)
                  .items_center()
                  .rounded(4)
                  .cursor_pointer()
                  .bg(on ? alpha(k.done, 0.16) : s.field)
                  .text_size(TEXT.xs)
                  .text_color(on ? k.done : k.muted)
                  .on_click((_e, cx) => {
                    this.composeWsId = w.id;
                    cx.notify();
                  })
                  .child(SquareMark(workspaceColor(w), 6))
                  .child(div().child(w.name));
              }),
            ),
        ),
      )
      .child(
        h_flex()
          .h(24)
          .items_center()
          .child(Input.new(this.newCardTitle).flex_1().h_full().text_size(TEXT.base).text_color(k.fg)),
      )
      .child(
        h_flex()
          .gap(6)
          .items_center()
          .child(div().flex_1().text_size(TEXT.xs).text_color(k.dim).child("Enter to add"))
          .child(
            Button(
              "bd-cmp-cancel",
              {
                label: "Cancel",
                variant: "ghost",
                size: "sm",
                onClick: (_e, cx) => {
                  this.composeColId = null;
                  cx.notify();
                },
              },
              k,
            ),
          )
          .child(
            Button(
              "bd-cmp-submit",
              {
                label: this.busy === "Create task" ? "Adding…" : "Create",
                variant: "primary",
                size: "sm",
                disabled: Boolean(this.busy),
                onClick: (_e, cx) => this.submitComposer(cx),
              },
              k,
            ),
          ),
      );
  }

  renderCard(entry, laneName, isMulti, liveAgents, liveTerms, k, s, cx) {
    const { ws, card, col, hasOverlap } = entry;
    const selected = Boolean(
      !this.colDraft &&
        !this.planningForWsId &&
        this.selectedCard &&
        this.selectedCard.wsId === ws.id &&
        this.selectedCard.cardId === card.id,
    );
    const pres = formatCardPresentation(card);
    const isDone = col.kind === "done";
    const liveAgent = isDone ? null : this.cardAgent(ws, card, col, liveAgents, liveTerms);
    const state = this.cardState(card, col, liveAgent, hasOverlap);
    const showStatePill = Boolean(state) && !(state.kind === "gate" && !isMulti);
    const pendingDecs = isDone ? 0 : countPendingDecisions(card);
    const firstPending = (card.decisions ?? []).find((d) => d.picked === null || d.picked === undefined);
    const isHighPriority = Number(card.priority || 0) > 0;
    const showStage = isMulti && col.name.toLowerCase() !== laneName.toLowerCase();
    const shotCount = (card.screenshots ?? []).length;
    const shownScopes = pres.scopes.slice(0, 2);
    const machineLabel = liveAgent ? this.agentMachineLabel(ws, liveAgent) : null;

    let agentRow = null;
    if (liveAgent) {
      const dotColor = liveAgent.blocked ? k.error : liveAgent.working ? k.working : k.dim;
      const wordColor = liveAgent.blocked ? k.error : liveAgent.working ? k.working : k.dim;
      agentRow = h_flex()
        .flex_none()
        .h(20)
        .gap(6)
        .items_center()
        .child(Dot(dotColor, 6))
        .child(div().flex_none().text_size(TEXT.xs).text_color(wordColor).child(this.agentStatusWord(liveAgent)))
        .child(div().flex_none().text_size(TEXT.xs).text_color(k.dim).child("·"))
        .child(
          div()
            .id(`bd-card-agent-${ws.id}-${card.id}`)
            .min_w(0)
            .truncate()
            .text_size(TEXT.xs)
            .text_color(k.muted)
            .cursor_pointer()
            .hover((st) => st.text_color(k.fg))
            .tooltip(liveAgent.softMatched ? `Matched by ${liveAgent.matchedTicket}, click to focus` : `Focus ${liveAgent.address}`)
            .on_click((_e, cx) => {
              cx.stop_propagation();
              this.focusLiveSession(liveAgent);
            })
            .child(liveAgent.name),
        )
        .when(Boolean(machineLabel), (h) =>
          h
            .child(div().flex_none().text_size(TEXT.xs).text_color(k.dim).child("·"))
            .child(div().flex_none().text_size(TEXT.xs).text_color(k.dim).child(machineLabel)),
        )
        .when(liveAgent.subCount > 0, (h) =>
          h.child(
            div()
              .flex_none()
              .text_size(TEXT.xs)
              .text_color(liveAgent.subBlockedCount > 0 ? k.error : k.dim)
              .child(`+${liveAgent.subCount} sub`),
          ),
        )
        .child(div().flex_1())
        .when(Boolean(liveAgent.softMatched && liveAgent.live), (h) =>
          h.child(
            Button(
              `bd-card-link-${ws.id}-${card.id}`,
              {
                icon: "link",
                variant: "ghost",
                size: "icon-sm",
                tooltip: `Link ${liveAgent.name} to ${card.id}`,
                onClick: (_e, cx) => {
                  cx.stop_propagation();
                  this.linkSessionToCard(ws, card, { address: liveAgent.address, title: liveAgent.name }, cx);
                },
              },
              k,
            ),
          ),
        );
    }

    return v_flex()
      .id(`bd-card-${ws.id}-${card.id}`)
      .flex_none()
      .px(12)
      .py(10)
      .gap(6)
      .rounded(8)
      .bg(selected ? s.cardSel : s.card)
      .border_1()
      .border_color(selected ? s.focus : s.cardLine)
      .when(isDone && !selected, (c) => c.opacity(0.6))
      .cursor_pointer()
      .hover((st) => st.bg(s.cardHover).border_color(selected ? s.focus : s.cardLineHover))
      .on_click((_e, cx) => this.selectCard(ws, card, cx))
      .child(
        h_flex()
          .flex_none()
          .h(16)
          .gap(6)
          .items_center()
          .when(isMulti, (h) =>
            h
              .child(SquareMark(workspaceColor(ws), 6))
              .child(div().flex_none().max_w(72).truncate().text_size(TEXT.xs).text_color(k.dim).child(ws.name)),
          )
          .child(Mono(card.id, { color: k.dim }, k))
          .when(Boolean(pres.issue), (h) => h.child(Chip(pres.issue, {}, k)))
          .when(pres.issues.length > 1, (h) => h.child(Mono(`+${pres.issues.length - 1}`, {}, k)))
          .when(isHighPriority, (h) =>
            h.child(
              div()
                .id(`bd-card-pri-${ws.id}-${card.id}`)
                .flex_none()
                .tooltip("High priority")
                .child(Dot(k.working, 6)),
            ),
          )
          .child(div().flex_1())
          .when(showStage, (h) => h.child(div().flex_none().text_size(TEXT.xs).text_color(k.dim).child(col.name)))
          .when(!showStage, (h) =>
            h
              .children(shownScopes.map((sc) => Chip(sc.short, { mono: false }, k)))
              .when(pres.scopes.length > 2, (h2) => h2.child(Mono(`+${pres.scopes.length - 2}`, {}, k))),
          )
          .when(shotCount > 0, (h) =>
            h.child(
              h_flex()
                .id(`bd-card-shots-${ws.id}-${card.id}`)
                .flex_none()
                .gap(4)
                .items_center()
                .tooltip(`${shotCount} ${shotCount === 1 ? "screenshot" : "screenshots"}`)
                .child(Icon("eye", { size: 12, color: k.dim }))
                .child(Mono(String(shotCount), {}, k)),
            ),
          )
          .when(showStatePill, (h) => h.child(Tag(state.label, { tone: state.tone }, k))),
      )
      .child(
        div()
          .flex_none()
          .max_h(36)
          .overflow_hidden()
          .text_size(TEXT.base)
          .line_height("18px")
          .text_color(isDone ? k.muted : k.fg)
          .whitespace_normal()
          .child(pres.cleanTitle),
      )
      .when(Boolean(agentRow), (c) => c.child(agentRow))
      .when(pendingDecs > 0, (c) =>
        c.child(
          h_flex()
            .flex_none()
            .child(
              Button(
                `bd-card-decide-${ws.id}-${card.id}`,
                {
                  label: `Decide · ${firstPending?.options?.length || pendingDecs} options`,
                  iconRight: "chevron-right",
                  variant: "secondary",
                  size: "sm",
                  onClick: (_e, cx) => {
                    cx.stop_propagation();
                    this.selectCard(ws, card, cx, { toggle: false });
                  },
                },
                k,
              ),
            ),
        ),
      );
  }

  renderRadio(on, k) {
    return h_flex()
      .size(14)
      .mt(2)
      .flex_none()
      .rounded(8)
      .items_center()
      .justify_center()
      .border_1()
      .border_color(on ? k.done : k.dim)
      .when(on, (el) => el.child(div().size(6).rounded(3).bg(k.done)));
  }

  renderCheckbox(on, k) {
    return h_flex()
      .size(14)
      .flex_none()
      .rounded(4)
      .items_center()
      .justify_center()
      .border_1()
      .border_color(on ? k.done : k.dim)
      .when(on, (el) => el.bg(k.done).child(Icon("check", { size: 10, color: k.primaryFg })));
  }

  renderInspectorSectionHeader(title, first, k, s) {
    return h_flex()
      .flex_none()
      .pt(first ? 0 : 14)
      .pb(6)
      .mt(first ? 0 : 12)
      .when(!first, (h) => h.border_t_1().border_color(s.lineSoft))
      .items_center()
      .gap(8)
      .child(div().text_size(TEXT.sm).font_medium().text_color(k.muted).child(title));
  }

  renderCardInspector(ws, card, liveAgents, liveTerms, unlinkedSessions, k, s, cx) {
    const key = cardKey(ws.id, card.id);
    const cols = ws.columns ?? [];
    const col = cols.find((c) => c.id === card.col) ?? { id: card.col, name: card.col, kind: "queue" };
    const colIdx = cols.findIndex((c) => c.id === col.id);
    const nextCol = col.approve_to ? cols.find((c) => c.id === col.approve_to) : cols[colIdx + 1] ?? null;
    const backCol = col.bounce_to ? cols.find((c) => c.id === col.bounce_to) : cols.find((c) => c.kind === "active") ?? cols[0] ?? null;

    const liveAgent = this.cardAgent(ws, card, col, liveAgents, liveTerms);
    const pres = formatCardPresentation(card);
    const sharedTrunk = ws.isolation === "shared-trunk";
    const hold = (typeof card.hold_reason === "string" ? card.hold_reason.trim() : card.hold_reason) || null;
    const stale = Boolean(card.stale_evidence);
    const hasPendingDecisions = (card.decisions ?? []).some((d) => d.picked === null || d.picked === undefined);
    const pickedObj = this.pickedMapFor(ws.id, card);
    const approveAllowed = canApproveWithDecisions(card, pickedObj);
    const blockingHold = hasPendingDecisions ? null : hold;
    const gateReady = !stale && (hasPendingDecisions || (col.kind === "gate" && !(liveAgent?.live && liveAgent.working) && !blockingHold));
    const hasNeedsBlock = Boolean(blockingHold || stale || gateReady);
    const showPoSummary = hasPoSummary(card);
    const hookLabel = gateHookLabel(col.gate_hook);
    const isHighPriority = Number(card.priority || 0) > 0;
    const summaryRows = showPoSummary
      ? [
          card.summary_changed?.trim() ? { label: "Changed", text: card.summary_changed.trim(), labelColor: k.dim } : null,
          card.summary_verified?.trim() ? { label: "Verified", text: card.summary_verified.trim(), labelColor: k.success } : null,
          card.summary_risk?.trim() ? { label: "Risk", text: card.summary_risk.trim(), labelColor: k.working } : null,
        ].filter(Boolean)
      : [];

    const orderedTracks = orderTracks(card.tracks);
    const briefLines = (card.brief ?? []).filter(Boolean);
    const checks = card.evidence ?? [];
    const shots = card.screenshots ?? [];
    const steps = card.steps ?? [];
    const showAllSteps = this.showAllActivity.has(key);
    const visibleSteps = showAllSteps ? steps : steps.slice(0, 3);

    const machineChoices = this.runMachineChoices(ws);
    const activeRunMachine = this.runMachineFor(ws);

    const asks = openAsks(card);
    const ask = asks[0] ?? null;
    const canFollowup = orderedTracks.some((t) => t.terminal);
    const followOpen = canFollowup && this.followupForKey === key;
    const followupButton = canFollowup
      ? Button(
          `bd-followup-open-${card.id}`,
          {
            label: "Follow up",
            icon: "terminal",
            variant: "ghost",
            size: "sm",
            tooltip: "Send round-2 instructions into the same worker session",
            onClick: (_e, cx) => {
              this.followupForKey = followOpen ? null : key;
              if (!followOpen) this.followupInput.focus();
              cx.notify();
            },
          },
          k,
        )
      : null;

    const asksBlock = ask
      ? v_flex()
          .flex_none()
          .p(12)
          .gap(8)
          .rounded(8)
          .bg(alpha(k.done, 0.05))
          .border_1()
          .border_color(alpha(k.done, 0.25))
          .child(
            h_flex()
              .gap(8)
              .items_center()
              .child(Dot(k.done, 8))
              .child(div().flex_1().text_size(TEXT.sm).font_medium().text_color(k.fg).child("Worker question"))
              .when(asks.length > 1, (h) => h.child(div().text_size(TEXT.xs).text_color(k.dim).child(`1 of ${asks.length}`)))
              .when(Boolean(ask.from_terminal), (h) => h.child(Mono(ask.from_terminal, { color: k.dim }, k))),
          )
          .child(div().text_size(TEXT.sm).text_color(k.fg).line_height(1.4).whitespace_normal().child(String(ask.question ?? "")))
          .child(fieldInput(this.replyInput, k, s, { height: 32, flex: false }))
          .child(
            h_flex()
              .gap(6)
              .items_center()
              .child(
                Button(
                  `bd-ask-reply-${card.id}`,
                  {
                    label: "Reply",
                    variant: "primary",
                    size: "sm",
                    disabled: Boolean(this.busy),
                    onClick: (_e, cx) => this.replyToAsk(ws, card, ask, false, cx),
                  },
                  k,
                ),
              )
              .child(
                Button(
                  `bd-ask-po-${card.id}`,
                  {
                    label: "Ask PO",
                    variant: "ghost",
                    size: "sm",
                    disabled: Boolean(this.busy),
                    tooltip: "Escalate as a decision for the product owner",
                    onClick: (_e, cx) => this.replyToAsk(ws, card, ask, true, cx),
                  },
                  k,
                ),
              )
              .when(Boolean(ask.escalated_to_po), (h) => h.child(div().text_size(TEXT.xs).text_color(k.dim).child("With PO"))),
          )
      : null;

    const followupBlock = followOpen
      ? v_flex()
          .flex_none()
          .pt(4)
          .gap(6)
          .child(fieldInput(this.followupInput, k, s, { height: 32, flex: false }))
          .child(
            h_flex()
              .gap(6)
              .items_center()
              .child(
                Button(
                  `bd-followup-send-${card.id}`,
                  {
                    label: "Send follow-up",
                    variant: "primary",
                    size: "sm",
                    disabled: Boolean(this.busy),
                    onClick: (_e, cx) => this.sendFollowup(ws, card, cx),
                  },
                  k,
                ),
              )
              .child(
                Button(
                  `bd-followup-cancel-${card.id}`,
                  {
                    label: "Cancel",
                    variant: "ghost",
                    size: "sm",
                    onClick: (_e, cx) => {
                      this.followupForKey = null;
                      cx.notify();
                    },
                  },
                  k,
                ),
              ),
          )
      : null;

    let needsBlock = null;
    if (blockingHold) {
      needsBlock = v_flex()
        .flex_none()
        .p(12)
        .gap(10)
        .rounded(8)
        .bg(alpha(k.error, 0.05))
        .border_1()
        .border_color(alpha(k.error, 0.2))
        .child(
          h_flex()
            .gap(8)
            .items_center()
            .child(Icon("alert", { size: 13, color: k.error }))
            .child(div().text_size(TEXT.sm).font_medium().text_color(k.fg).child("On hold")),
        )
        .child(div().text_size(TEXT.sm).text_color(k.muted).whitespace_normal().child(blockingHold))
        .child(
          h_flex()
            .gap(6)
            .child(
              Button(
                `bd-insp-resume-${card.id}`,
                {
                  label: "Resume task",
                  variant: "secondary",
                  size: "sm",
                  onClick: (_e, cx) => this.resumeCard(ws.id, card.id, cx),
                },
                k,
              ),
            ),
        );
    } else if (stale) {
      needsBlock = v_flex()
        .flex_none()
        .p(12)
        .gap(10)
        .rounded(8)
        .bg(alpha(k.working, 0.05))
        .border_1()
        .border_color(alpha(k.working, 0.2))
        .child(
          h_flex()
            .gap(8)
            .items_center()
            .child(Icon("rotate-ccw", { size: 13, color: k.working }))
            .child(div().text_size(TEXT.sm).font_medium().text_color(k.fg).child("Checks outdated")),
        )
        .child(
          div()
            .text_size(TEXT.sm)
            .text_color(k.muted)
            .whitespace_normal()
            .child("New commits were pushed after the last verification run. Verify and mark checks current to unlock approval."),
        )
        .child(
          h_flex()
            .gap(6)
            .child(
              Button(
                `bd-insp-reval-${card.id}`,
                {
                  label: "Mark checks current",
                  icon: "rotate-ccw",
                  variant: "primary",
                  size: "sm",
                  onClick: (_e, cx) => this.revalidateCard(ws.id, card.id, cx),
                },
                k,
              ),
            ),
        );
    } else if (gateReady) {
      const approveTitle = `${col.approve_label || "Approve"}${nextCol ? ` → ${nextCol.name}` : ""}`;
      needsBlock = v_flex()
        .flex_none()
        .p(12)
        .gap(10)
        .rounded(8)
        .bg(alpha(k.done, 0.05))
        .border_1()
        .border_color(alpha(k.done, 0.25))
        .child(
          h_flex()
            .gap(8)
            .items_center()
            .child(Dot(k.done, 8))
            .child(
              div()
                .flex_1()
                .text_size(TEXT.sm)
                .font_medium()
                .text_color(k.fg)
                .child(hasPendingDecisions ? "Needs your decision" : "Ready for your review"),
            )
            .when(Boolean(col.diff_last_writer), (h) =>
              h.child(div().text_size(TEXT.xs).text_color(k.dim).child("reviewer ≠ writer")),
            ),
        )
        .children(
          (card.decisions ?? []).map((dec) => {
            const picked = this.pickedFor(ws.id, card, dec);
            return v_flex()
              .flex_none()
              .gap(4)
              .child(div().text_size(TEXT.sm).font_medium().text_color(k.fg).child(dec.title))
              .children(
                (dec.options ?? []).map((opt, optIdx) => {
                  const on = picked === optIdx;
                  return h_flex()
                    .id(`bd-dec-${ws.id}-${card.id}-${dec.id}-${optIdx}`)
                    .flex_none()
                    .px(10)
                    .py(8)
                    .gap(10)
                    .items_start()
                    .rounded(6)
                    .cursor_pointer()
                    .when(on, (r) => r.bg(alpha(k.done, 0.12)))
                    .when(!on, (r) => r.hover((st) => st.bg(s.field)))
                    .on_click((_e, cx) => {
                      this.pickedDecisions.set(`${ws.id}:${card.id}:${dec.id}`, optIdx);
                      cx.notify();
                    })
                    .child(this.renderRadio(on, k))
                    .child(
                      v_flex()
                        .flex_1()
                        .min_w(0)
                        .gap(1)
                        .child(div().text_size(TEXT.sm).font_medium().text_color(k.fg).child(opt.title))
                        .when(Boolean(opt.desc), (d) =>
                          d.child(div().text_size(TEXT.xs).text_color(k.dim).whitespace_normal().child(opt.desc)),
                        ),
                    );
                }),
              );
          }),
        )
        .when(this.bounceForKey === key, (nb) =>
          nb.child(
            v_flex()
              .flex_none()
              .gap(8)
              .child(fieldInput(this.bounceNote, k, s, { height: 34, flex: false }))
              .child(
                h_flex()
                  .gap(6)
                  .items_center()
                  .child(
                    Button(
                      `bd-insp-bounce-send-${card.id}`,
                      {
                        label: backCol ? `Send back to ${backCol.name}` : "Send back",
                        icon: "rotate-ccw",
                        variant: "secondary",
                        size: "sm",
                        onClick: (_e, cx) => this.bounceCard(ws, card, cx),
                      },
                      k,
                    ),
                  )
                  .child(
                    Button(
                      `bd-insp-bounce-cancel-${card.id}`,
                      {
                        label: "Cancel",
                        variant: "ghost",
                        size: "sm",
                        onClick: (_e, cx) => {
                          this.bounceForKey = null;
                          cx.notify();
                        },
                      },
                      k,
                    ),
                  ),
              ),
          ),
        )
        .when(this.bounceForKey !== key, (nb) =>
          nb
            .child(
              h_flex()
                .gap(6)
                .items_center()
                .child(
                  Button(
                    `bd-insp-approve-${card.id}`,
                    {
                      label: approveTitle,
                      icon: "check",
                      variant: "primary",
                      size: "md",
                      disabled: !approveAllowed,
                      onClick: (_e, cx) => this.approveCard(ws, card, cx),
                    },
                    k,
                  ),
                )
                .child(
                  Button(
                    `bd-insp-bounce-open-${card.id}`,
                    {
                      label: "Send back",
                      variant: "ghost",
                      size: "md",
                      onClick: (_e, cx) => {
                        this.bounceForKey = key;
                        this.bounceNote.focus();
                        cx.notify();
                      },
                    },
                    k,
                  ),
                )
                .when(!approveAllowed, (h) =>
                  h.child(div().text_size(TEXT.xs).text_color(k.dim).child("Pick an option")),
                ),
            )
            .when(Boolean(hookLabel), (nb2) =>
              nb2.child(
                h_flex()
                  .gap(6)
                  .items_center()
                  .child(Icon("git-branch", { size: 11, color: k.dim }))
                  .child(div().text_size(TEXT.xs).text_color(k.dim).child(`Runs on approve: ${hookLabel}`)),
              ),
            ),
        );
    }

    const agentDotColor = liveAgent?.blocked ? k.error : liveAgent?.working ? k.working : k.dim;
    const agentBlock = liveAgent
      ? v_flex()
          .flex_none()
          .gap(4)
          .child(
            h_flex()
              .min_h(32)
              .px(8)
              .gap(8)
              .items_center()
              .rounded(6)
              .hover((st) => st.bg(s.field))
              .child(Dot(agentDotColor, 6))
              .child(div().text_size(TEXT.sm).font_medium().text_color(k.fg).child(liveAgent.name))
              .child(
                div()
                  .flex_1()
                  .min_w(0)
                  .truncate()
                  .text_size(TEXT.sm)
                  .text_color(k.dim)
                  .child(
                    [liveAgent.tool, this.agentMachineLabel(ws, liveAgent), liveAgent.since ? ageText(liveAgent.since) : null]
                      .filter(Boolean)
                      .join(" · "),
                  ),
              )
              .when(liveAgent.blocked, (h) => h.child(Tag("Needs you", { tone: "red" }, k)))
              .when(Boolean(liveAgent.softMatched && liveAgent.live), (h) =>
                h.child(
                  Button(
                    `bd-insp-softlink-${card.id}`,
                    {
                      label: "Link",
                      icon: "link",
                      variant: "ghost",
                      size: "sm",
                      tooltip: `Matched by ${liveAgent.matchedTicket}, link ${liveAgent.name} to ${card.id}`,
                      onClick: (_e, cx) => this.linkSessionToCard(ws, card, { address: liveAgent.address, title: liveAgent.name }, cx),
                    },
                    k,
                  ),
                ),
              )
              .when(Boolean(followupButton), (h) => h.child(followupButton))
              .child(
                Button(
                  `bd-insp-peek-${card.id}`,
                  {
                    label: "Focus",
                    icon: "terminal",
                    variant: "ghost",
                    size: "sm",
                    tooltip: `Focus ${liveAgent.address}`,
                    onClick: () => this.focusLiveSession(liveAgent),
                  },
                  k,
                ),
              ),
          )
          .when(Boolean(liveAgent.softMatched), (v) =>
            v.child(
              div()
                .px(8)
                .text_size(TEXT.xs)
                .text_color(k.dim)
                .child(`Matched by ticket ${liveAgent.matchedTicket}, not linked yet`),
            ),
          )
          .when((liveAgent.subSessions ?? []).length > 0, (v) =>
            v.child(
              v_flex()
                .flex_none()
                .ml(10)
                .pl(10)
                .gap(2)
                .border_l_1()
                .border_color(s.lineSoft)
                .children(
                  liveAgent.subSessions.map((sub, idx) => {
                    const subDot = sub.blocked
                      ? k.error
                      : sub.working
                        ? k.working
                        : sub.status === "done"
                          ? k.success
                          : k.dim;
                    return h_flex()
                      .id(`bd-insp-sub-${card.id}-${idx}`)
                      .min_h(28)
                      .pl((Math.max(1, sub.depth) - 1) * 10)
                      .pr(4)
                      .gap(8)
                      .items_center()
                      .rounded(4)
                      .hover((st) => st.bg(s.field))
                      .child(Dot(subDot, 5, sub.status === "idle"))
                      .child(div().truncate().text_size(TEXT.xs).font_medium().text_color(k.fg).child(sub.title))
                      .child(
                        div()
                          .flex_1()
                          .min_w(0)
                          .truncate()
                          .text_size(TEXT.xs)
                          .text_color(k.dim)
                          .child([sub.tool, sub.machine].filter(Boolean).join(" · ")),
                      )
                      .when(sub.blocked, (r) => r.child(Tag("Needs you", { tone: "red" }, k)))
                      .child(
                        Button(
                          `bd-insp-sub-peek-${card.id}-${idx}`,
                          {
                            label: "Peek",
                            variant: "ghost",
                            size: "sm",
                            tooltip: `Peek sub-session ${sub.address}`,
                            onClick: () => run("terminal.peek", { terminal: sub.address }),
                          },
                          k,
                        ),
                      );
                  }),
                ),
            ),
          )
      : this.runPickerForKey === key
        ? v_flex()
            .flex_none()
            .py(4)
            .gap(8)
            .child(
              Segmented(
                `bd-run-tool-${card.id}`,
                RUN_TOOLS,
                this.runTool,
                (id, cx) => {
                  this.runTool = id;
                  cx.notify();
                },
                k,
              ),
            )
            .when(machineChoices.length > 1, (v) =>
              v.child(
                Segmented(
                  `bd-run-mach-${card.id}`,
                  machineChoices,
                  activeRunMachine,
                  (id, cx) => {
                    this.runMachine = id;
                    cx.notify();
                  },
                  k,
                ),
              ),
            )
            .child(
              div()
                .text_size(TEXT.xs)
                .text_color(k.dim)
                .whitespace_normal()
                .child(
                  `Starts a Herdr agent terminal on ${machineChoices.find((m) => m.id === activeRunMachine)?.label || "This Mac"}, ${
                    sharedTrunk ? "in shared trunk" : "in a fresh worktree"
                  }, with this brief`,
                ),
            )
            .child(
              h_flex()
                .gap(6)
                .items_center()
                .child(
                  Button(
                    `bd-run-go-${card.id}`,
                    {
                      label: `Start ${RUN_TOOLS.find((t) => t.id === this.runTool)?.label || this.runTool}`,
                      icon: "play",
                      variant: "primary",
                      size: "sm",
                      disabled: Boolean(this.busy),
                      onClick: (_e, cx) => this.launchAgentForCard(ws, card, cx),
                    },
                    k,
                  ),
                )
                .child(
                  Button(
                    `bd-run-cancel-${card.id}`,
                    {
                      label: "Cancel",
                      variant: "ghost",
                      size: "sm",
                      onClick: (_e, cx) => {
                        this.runPickerForKey = null;
                        cx.notify();
                      },
                    },
                    k,
                  ),
                ),
            )
        : this.linkPickerForKey === key
          ? v_flex()
              .flex_none()
              .py(4)
              .gap(4)
              .child(
                h_flex()
                  .gap(8)
                  .items_center()
                  .child(div().flex_1().text_size(TEXT.xs).text_color(k.dim).child("Pick a running session to attach"))
                  .child(
                    Button(
                      `bd-link-cancel-${card.id}`,
                      {
                        label: "Cancel",
                        variant: "ghost",
                        size: "sm",
                        onClick: (_e, cx) => {
                          this.linkPickerForKey = null;
                          cx.notify();
                        },
                      },
                      k,
                    ),
                  ),
              )
              .children(
                (unlinkedSessions ?? []).slice(0, 6).map((sess, idx) =>
                  h_flex()
                    .id(`bd-link-pick-${card.id}-${idx}`)
                    .min_h(30)
                    .px(8)
                    .gap(8)
                    .items_center()
                    .rounded(6)
                    .bg(s.field)
                    .cursor_pointer()
                    .hover((st) => st.bg(s.cardHover))
                    .on_click((_e, cx) => this.linkSessionToCard(ws, card, sess, cx))
                    .child(Dot(sess.blocked ? k.error : sess.working ? k.working : k.dim, 6))
                    .child(div().flex_1().min_w(0).truncate().text_size(TEXT.xs).font_medium().text_color(k.fg).child(sess.title))
                    .child(
                      div()
                        .flex_none()
                        .text_size(TEXT.xs)
                        .text_color(k.dim)
                        .child([sess.spaceName, sess.subCount ? `+${sess.subCount} sub` : null].filter(Boolean).join(" · ")),
                    ),
                ),
              )
          : v_flex()
              .flex_none()
              .gap(6)
              .child(
                h_flex()
              .min_h(32)
              .gap(6)
              .items_center()
              .child(div().flex_1().text_size(TEXT.sm).text_color(k.dim).child(canFollowup ? "Not live" : "Not started"))
              .when(Boolean(followupButton), (h) => h.child(followupButton))
              .when((unlinkedSessions ?? []).length > 0, (h) =>
                h.child(
                  Button(
                    `bd-link-open-${card.id}`,
                    {
                      label: "Link session",
                      icon: "link",
                      variant: "ghost",
                      size: "sm",
                      tooltip: "Attach an existing live Herdr session to this card",
                      onClick: (_e, cx) => {
                        this.linkPickerForKey = key;
                        this.runPickerForKey = null;
                        cx.notify();
                      },
                    },
                    k,
                  ),
                ),
              )
              .child(
                Button(
                  `bd-run-open-${card.id}`,
                  {
                    label: "Run agent",
                    icon: "play",
                    variant: "secondary",
                    size: "sm",
                    onClick: (_e, cx) => {
                      this.runPickerForKey = key;
                      this.linkPickerForKey = null;
                      if (RUN_TOOLS.some((t) => t.id === ws.autopilot_tool)) this.runTool = ws.autopilot_tool;
                      cx.notify();
                    },
                  },
                  k,
                ),
              ),
              )
              .when(checkoutMachines(ws).length > 1, (v) =>
                v.child(
                  h_flex()
                    .gap(8)
                    .items_center()
                    .child(div().flex_none().text_size(TEXT.xs).text_color(k.dim).child("Run on"))
                    .child(
                      Segmented(
                        `bd-run-on-${card.id}`,
                        machineChoices,
                        activeRunMachine,
                        (id, cx) => {
                          this.runMachine = id;
                          cx.notify();
                        },
                        k,
                      ),
                    ),
                ),
              );

    return v_flex()
      .id("bd-inspector")
      .w(348)
      .flex_none()
      .h_full()
      .min_h(0)
      .overflow_hidden()
      .border_l_1()
      .border_color(s.line)
      .bg(s.canvas)
      .child(
        v_flex()
          .flex_none()
          .px(16)
          .pt(14)
          .pb(12)
          .gap(8)
          .child(
            h_flex()
              .gap(8)
              .items_center()
              .child(SquareMark(workspaceColor(ws), 8))
              .child(
                div()
                  .id(`bd-insp-ws-${ws.id}`)
                  .flex_1()
                  .min_w(0)
                  .truncate()
                  .text_size(TEXT.xs)
                  .text_color(k.dim)
                  .cursor_pointer()
                  .hover((st) => st.text_color(k.fg))
                  .tooltip(`Focus ${ws.name} board`)
                  .on_click((_e, cx) => this.applyContext({ kind: "ws", wsId: ws.id }, cx))
                  .child(`${ws.group || "Personal"} · ${ws.name}`),
              )
              .child(
                Button(
                  "bd-insp-close",
                  {
                    icon: "x",
                    variant: "ghost",
                    size: "icon-sm",
                    tooltip: "Close inspector",
                    onClick: (_e, cx) => {
                      this.selectedCard = null;
                      this.bounceForKey = null;
                      this.runPickerForKey = null;
                      this.followupForKey = null;
                      this.stagePickerOpen = false;
                      cx.notify();
                    },
                  },
                  k,
                ),
              ),
          )
          .child(
            h_flex()
              .gap(8)
              .items_center()
              .min_w(0)
              .child(Mono(card.id, { color: k.muted }, k))
              .when(isHighPriority, (h) =>
                h.child(
                  div()
                    .id(`bd-insp-pri-${ws.id}-${card.id}`)
                    .flex_none()
                    .tooltip("High priority")
                    .child(Dot(k.working, 6)),
                ),
              )
              .children(pres.issues.slice(0, 3).map((ref) => Chip(ref, {}, k)))
              .child(
                h_flex()
                  .id(`bd-insp-stage-${card.id}`)
                  .min_w(0)
                  .cursor_pointer()
                  .tooltip(`${col.name}, click to move to another column`)
                  .on_click((_e, cx) => {
                    this.stagePickerOpen = !this.stagePickerOpen;
                    cx.notify();
                  })
                  .child(Tag(col.name, { dot: kindColor(col.kind, k) }, k)),
              ),
          )
          .when(this.stagePickerOpen, (hdr) =>
            hdr.child(
              h_flex()
                .gap(4)
                .flex_wrap()
                .items_center()
                .child(div().text_size(TEXT.xs).text_color(k.dim).child("Move:"))
                .children(
                  cols.map((c) => {
                    const active = c.id === card.col;
                    return h_flex()
                      .id(`bd-move-${card.id}-${c.id}`)
                      .h(22)
                      .px(8)
                      .gap(4)
                      .items_center()
                      .rounded(4)
                      .cursor_pointer()
                      .bg(active ? k.raised : s.field)
                      .text_size(TEXT.xs)
                      .text_color(active ? k.fg : k.muted)
                      .hover((st) => st.bg(k.hover).text_color(k.fg))
                      .on_click((_e, cx) => {
                        this.stagePickerOpen = false;
                        if (!active) {
                          this.runAction(`Move to ${c.name}`, "board.move_card", { workspace_id: ws.id, card_id: card.id, to_col: c.id }, cx);
                        } else {
                          cx.notify();
                        }
                      })
                      .child(Dot(kindColor(c.kind, k), 5))
                      .child(div().child(c.name));
                  }),
                ),
            ),
          )
          .child(div().text_size(TEXT.lg).font_medium().line_height("22px").text_color(k.fg).whitespace_normal().child(pres.cleanTitle))
          .when(pres.scopes.length > 0, (hdr) =>
            hdr.child(
              h_flex()
                .gap(6)
                .items_center()
                .flex_wrap()
                .children(pres.scopes.map((sc) => Chip(sc.short, { mono: false }, k))),
            ),
          ),
      )
      .child(
        v_flex()
          .id("bd-insp-body")
          .flex_1()
          .w_full()
          .min_h(0)
          .px(16)
          .pb(20)
          .overflow_y_scrollbar()
          .when(showPoSummary, (b) =>
            b.child(
              v_flex()
                .id(`bd-insp-summary-${ws.id}-${card.id}`)
                .flex_none()
                .mb(hasNeedsBlock ? 10 : 0)
                .p(10)
                .gap(6)
                .rounded(8)
                .bg(s.card)
                .border_1()
                .border_color(s.cardLine)
                .children(
                  summaryRows.map((row) =>
                    h_flex()
                      .flex_none()
                      .gap(10)
                      .items_start()
                      .child(
                        div()
                          .w(56)
                          .flex_none()
                          .text_size(TEXT.xs)
                          .font_medium()
                          .text_color(row.labelColor)
                          .child(row.label),
                      )
                      .child(
                        div()
                          .flex_1()
                          .min_w(0)
                          .text_size(TEXT.sm)
                          .text_color(k.fg)
                          .line_height(1.4)
                          .whitespace_normal()
                          .child(row.text),
                      ),
                  ),
                ),
            ),
          )
          .when(Boolean(asksBlock), (b) => b.child(asksBlock))
          .when(Boolean(needsBlock), (b) => b.child(needsBlock))
          .child(
            this.renderInspectorSectionHeader(
              liveAgent?.subCount > 0 ? `Agent · ${liveAgent.subCount} sub` : "Agent",
              !(hasNeedsBlock || showPoSummary || asksBlock),
              k,
              s,
            ),
          )
          .child(agentBlock)
          .when(Boolean(followupBlock), (b) => b.child(followupBlock))
          .when(briefLines.length > 0, (b) =>
            b
              .child(this.renderInspectorSectionHeader("Brief", false, k, s))
              .child(
                v_flex()
                  .flex_none()
                  .gap(4)
                  .children(
                    briefLines.map((line) =>
                      div().text_size(TEXT.sm).text_color(k.muted).line_height(1.5).whitespace_normal().child(line),
                    ),
                  ),
              ),
          )
          .when(orderedTracks.length > 0 || (card.scopes ?? []).length > 0, (b) =>
            b
              .child(this.renderInspectorSectionHeader("Scope", false, k, s))
              .children(
                orderedTracks.length > 0
                  ? orderedTracks.map((t, idx) => {
                      const deps = trackDeps(t);
                      const status = String(t.status || "pending").toLowerCase();
                      return h_flex()
                        .id(`bd-repo-${card.id}-${idx}`)
                        .min_h(32)
                        .px(8)
                        .gap(8)
                        .items_center()
                        .rounded(6)
                        .hover((st) => st.bg(s.field))
                        .child(Icon("git-branch", { size: 12, color: k.dim }))
                        .child(div().text_size(TEXT.sm).font_medium().text_color(k.fg).child(t.label || t.repo || `repo-${idx + 1}`))
                        .child(
                          div()
                            .flex_1()
                            .min_w(0)
                            .truncate()
                            .text_size(TEXT.sm)
                            .text_color(k.dim)
                            .child(
                              t.branch ||
                                (deps.length
                                  ? `after ${deps.join(", ")}`
                                  : sharedTrunk
                                    ? `${this.trunkFor(ws, t.repo || t.label)} · shared trunk`
                                    : "Branch on first run"),
                            ),
                        )
                        .when(Boolean(t.pr), (h) => h.child(div().flex_none().text_size(TEXT.xs).text_color(k.done).child(String(t.pr))))
                        .when(Boolean(t.terminal), (h) =>
                          h.child(
                            Button(
                              `bd-repo-peek-${card.id}-${idx}`,
                              {
                                icon: "terminal",
                                variant: "ghost",
                                size: "icon-sm",
                                tooltip: `Peek ${t.terminal}`,
                                onClick: () => run("terminal.peek", { terminal: t.terminal }),
                              },
                              k,
                            ),
                          ),
                        )
                        .child(StatusDot(status, k, 6));
                    })
                  : (card.scopes ?? []).map((sc, idx) =>
                      h_flex()
                        .id(`bd-scope-row-${card.id}-${idx}`)
                        .min_h(30)
                        .px(8)
                        .gap(8)
                        .items_center()
                        .rounded(6)
                        .child(Icon("git-branch", { size: 12, color: k.dim }))
                        .child(div().text_size(TEXT.sm).font_medium().text_color(k.fg).child(sc))
                        .child(
                          div()
                            .flex_1()
                            .min_w(0)
                            .truncate()
                            .text_size(TEXT.sm)
                            .text_color(k.dim)
                            .child(sharedTrunk ? `${this.trunkFor(ws, sc)} · shared trunk` : "Branch on first run"),
                        ),
                    ),
              ),
          )
          .when(checks.length > 0 || shots.length > 0, (b) =>
            b
              .child(this.renderInspectorSectionHeader("Checks", false, k, s))
              .children(
                checks.map((ev) =>
                  h_flex()
                    .min_h(28)
                    .gap(8)
                    .items_center()
                    .child(Icon(ev.ok ? "check" : "x", { size: 12, color: ev.ok ? k.success : k.error }))
                    .child(div().flex_1().text_size(TEXT.sm).text_color(ev.ok ? k.muted : k.error).whitespace_normal().child(ev.text)),
                ),
              )
              .children(
                shots.map((sh, idx) => {
                  const shotKey = `${key}:${idx}`;
                  const expanded = this.expandedShots.has(shotKey);
                  const hasAsset = !checking() && Boolean(sh.asset && typeof sh.asset === "string");
                  if (hasAsset) {
                    return v_flex()
                      .id(`bd-shot-card-${ws.id}-${card.id}-${idx}`)
                      .flex_none()
                      .mt(6)
                      .rounded(6)
                      .bg(s.card)
                      .border_1()
                      .border_color(s.cardLine)
                      .overflow_hidden()
                      .child(
                        div()
                          .id(`bd-shot-img-${ws.id}-${card.id}-${idx}`)
                          .w_full()
                          .h(expanded ? 280 : 150)
                          .overflow_hidden()
                          .bg(s.field)
                          .border_b_1()
                          .border_color(s.lineSoft)
                          .cursor_pointer()
                          .tooltip(expanded ? "Click to shrink preview" : "Click to expand preview")
                          .on_click((_e, cx) => {
                            if (this.expandedShots.has(shotKey)) this.expandedShots.delete(shotKey);
                            else this.expandedShots.add(shotKey);
                            cx.notify();
                          })
                          .child(image(sh.asset).w_full().h_full()),
                      )
                      .child(
                        h_flex()
                          .flex_none()
                          .px(10)
                          .py(8)
                          .gap(8)
                          .items_center()
                          .child(
                            v_flex()
                              .flex_1()
                              .min_w(0)
                              .gap(1)
                              .child(div().truncate().text_size(TEXT.sm).font_medium().text_color(k.fg).child(sh.label || sh.path || "Screenshot"))
                              .when(Boolean(sh.caption), (v) =>
                                v.child(div().truncate().text_size(TEXT.xs).text_color(k.dim).child(sh.caption)),
                              ),
                          )
                          .when(Boolean(sh.path) && !ws.remote_machine, (h) =>
                            h.child(
                              Button(
                                `bd-shot-open-${ws.id}-${card.id}-${idx}`,
                                {
                                  label: "Open",
                                  icon: "external",
                                  variant: "ghost",
                                  size: "sm",
                                  tooltip: `Open ${sh.path}`,
                                  onClick: (_e, cx) => this.openScreenshot(ws, sh.path, cx),
                                },
                                k,
                              ),
                            ),
                          ),
                      );
                  }
                  return h_flex()
                    .id(`bd-shot-row-${ws.id}-${card.id}-${idx}`)
                    .flex_none()
                    .min_h(32)
                    .mt(4)
                    .px(8)
                    .gap(8)
                    .items_center()
                    .rounded(6)
                    .bg(s.card)
                    .border_1()
                    .border_color(s.lineSoft)
                    .child(Icon("eye", { size: 12, color: k.info }))
                    .child(
                      v_flex()
                        .flex_1()
                        .min_w(0)
                        .gap(1)
                        .child(div().truncate().text_size(TEXT.sm).text_color(k.muted).child(sh.label || sh.path || "Screenshot"))
                        .when(Boolean(sh.caption), (v) =>
                          v.child(div().truncate().text_size(TEXT.xs).text_color(k.dim).child(sh.caption)),
                        ),
                    )
                    .when(Boolean(sh.path) && !ws.remote_machine, (h) =>
                      h.child(
                        Button(
                          `bd-shot-open-${ws.id}-${card.id}-${idx}`,
                          {
                            label: "Open",
                            icon: "external",
                            variant: "ghost",
                            size: "sm",
                            tooltip: `Open ${sh.path}`,
                            onClick: (_e, cx) => this.openScreenshot(ws, sh.path, cx),
                          },
                          k,
                        ),
                      ),
                    );
                }),
              ),
          )
          .when(steps.length > 0, (b) =>
            b
              .child(this.renderInspectorSectionHeader("Steps", false, k, s))
              .children(
                visibleSteps.map((st, idx) => {
                  const stepKey = `${key}:${idx}`;
                  const open = this.expandedSteps.has(stepKey);
                  const hasLog = Boolean(st.log);
                  return v_flex()
                    .flex_none()
                    .child(
                      h_flex()
                        .id(`bd-step-${ws.id}-${card.id}-${idx}`)
                        .min_h(30)
                        .px(8)
                        .gap(8)
                        .items_center()
                        .rounded(6)
                        .when(hasLog, (row) =>
                          row
                            .cursor_pointer()
                            .hover((st2) => st2.bg(s.field))
                            .on_click((_e, cx) => {
                              if (this.expandedSteps.has(stepKey)) this.expandedSteps.delete(stepKey);
                              else this.expandedSteps.add(stepKey);
                              cx.notify();
                            }),
                        )
                        .child(StatusDot(st.status || "done", k, 6))
                        .child(div().flex_none().text_size(TEXT.sm).font_medium().text_color(k.fg).child(st.name))
                        .child(div().flex_1().min_w(0).truncate().text_size(TEXT.sm).text_color(k.muted).child(st.summary || ""))
                        .when(Boolean(st.dur), (h) => h.child(div().flex_none().text_size(TEXT.xs).text_color(k.dim).child(st.dur)))
                        .when(hasLog, (h) => h.child(Icon(open ? "chevron-down" : "chevron-right", { size: 11, color: k.dim }))),
                    )
                    .when(open && hasLog, (sp) =>
                      sp.child(
                        div()
                          .flex_none()
                          .my(4)
                          .p(10)
                          .rounded(6)
                          .bg(s.field)
                          .text_size(TEXT.xs)
                          .text_color(k.muted)
                          .whitespace_normal()
                          .child(String(st.log).slice(0, 4000)),
                      ),
                    );
                }),
              )
              .when(steps.length > 3, (v) =>
                v.child(
                  h_flex()
                    .pt(4)
                    .child(
                      Button(
                        `bd-act-toggle-${card.id}`,
                        {
                          label: showAllSteps ? "Show fewer" : `Show ${steps.length - 3} more`,
                          variant: "ghost",
                          size: "sm",
                          onClick: (_e, cx) => {
                            if (showAllSteps) this.showAllActivity.delete(key);
                            else this.showAllActivity.add(key);
                            cx.notify();
                          },
                        },
                        k,
                      ),
                    ),
                ),
              ),
          ),
      );
  }

  renderColumnSettings(ws, k, s, cx) {
    const draft = this.colDraft;
    const cols = ws.columns ?? [];
    const idx = cols.findIndex((c) => c.id === draft.id);
    const otherCols = cols.filter((c) => c.id !== draft.id);
    const canDelete = cols.length > 2;

    const guardRow = (id, label, on, onToggle) =>
      h_flex()
        .id(id)
        .h(30)
        .gap(8)
        .items_center()
        .rounded(6)
        .px(6)
        .cursor_pointer()
        .hover((st) => st.bg(s.field))
        .on_click(onToggle)
        .child(this.renderCheckbox(on, k))
        .child(div().text_size(TEXT.sm).text_color(k.muted).child(label));

    const targetChips = (prefix, selectedId, defaultLabel, onPick) =>
      h_flex()
        .gap(4)
        .flex_wrap()
        .child(
          h_flex()
            .id(`${prefix}-none`)
            .h(24)
            .px(8)
            .items_center()
            .rounded(4)
            .cursor_pointer()
            .bg(!selectedId ? k.raised : s.field)
            .text_size(TEXT.xs)
            .text_color(!selectedId ? k.fg : k.dim)
            .on_click((_e, cx) => onPick(null, cx))
            .child(defaultLabel),
        )
        .children(
          otherCols.map((c) => {
            const on = selectedId === c.id;
            return h_flex()
              .id(`${prefix}-${c.id}`)
              .h(24)
              .px(8)
              .gap(4)
              .items_center()
              .rounded(4)
              .cursor_pointer()
              .bg(on ? k.raised : s.field)
              .text_size(TEXT.xs)
              .text_color(on ? k.fg : k.dim)
              .on_click((_e, cx) => onPick(c.id, cx))
              .child(Dot(kindColor(c.kind, k), 5))
              .child(div().child(c.name));
          }),
        );

    return v_flex()
      .id("bd-col-settings")
      .w(400)
      .flex_none()
      .h_full()
      .min_h(0)
      .overflow_hidden()
      .border_l_1()
      .border_color(s.line)
      .bg(s.canvas)
      .child(
        v_flex()
          .flex_none()
          .px(16)
          .pt(14)
          .pb(12)
          .gap(8)
          .child(
            h_flex()
              .gap(8)
              .items_center()
              .child(div().flex_1().text_size(TEXT.xs).text_color(k.dim).child(`Column settings · ${ws.name}`))
              .child(
                Button(
                  "bd-cs-left",
                  {
                    label: "←",
                    variant: "ghost",
                    size: "sm",
                    disabled: idx <= 0,
                    tooltip: "Move column left",
                    onClick: (_e, cx) => this.reorderEditingCol(ws, -1, cx),
                  },
                  k,
                ),
              )
              .child(
                Button(
                  "bd-cs-right",
                  {
                    label: "→",
                    variant: "ghost",
                    size: "sm",
                    disabled: idx >= cols.length - 1,
                    tooltip: "Move column right",
                    onClick: (_e, cx) => this.reorderEditingCol(ws, 1, cx),
                  },
                  k,
                ),
              )
              .child(
                Button(
                  "bd-cs-close",
                  {
                    icon: "x",
                    variant: "ghost",
                    size: "icon-sm",
                    tooltip: "Close column settings",
                    onClick: (_e, cx) => {
                      this.colDraft = null;
                      this.colEditWsId = null;
                      cx.notify();
                    },
                  },
                  k,
                ),
              ),
          )
          .child(div().text_size(TEXT.lg).font_medium().text_color(k.fg).child(draft.name || draft.id)),
      )
      .child(
        v_flex()
          .id("bd-cs-body")
          .flex_1()
          .w_full()
          .min_h(0)
          .px(16)
          .pb(20)
          .gap(12)
          .overflow_y_scrollbar()
          .child(
            v_flex()
              .flex_none()
              .gap(6)
              .child(div().text_size(TEXT.xs).text_color(k.dim).child("Name"))
              .child(fieldInput(this.colNameInput, k, s, { flex: false })),
          )
          .child(
            v_flex()
              .flex_none()
              .gap(6)
              .child(div().text_size(TEXT.xs).text_color(k.dim).child("Type"))
              .child(
                Segmented(
                  "bd-cs-kind",
                  COLUMN_KINDS.map((ck) => ({ id: ck.id, label: ck.label, dot: kindColor(ck.id, k) })),
                  draft.kind,
                  (kind, cx) => {
                    this.colDraft = { ...this.colDraft, kind };
                    cx.notify();
                  },
                  k,
                ),
              ),
          )
          .when(draft.kind === "gate", (v) =>
            v
              .child(
                v_flex()
                  .flex_none()
                  .gap(6)
                  .child(div().text_size(TEXT.xs).text_color(k.dim).child("Approve button label"))
                  .child(fieldInput(this.colApproveLabelInput, k, s, { flex: false })),
              )
              .child(
                v_flex()
                  .flex_none()
                  .gap(6)
                  .child(div().text_size(TEXT.xs).text_color(k.dim).child("When approved →"))
                  .child(
                    targetChips("bd-cs-app", draft.approve_to, "Next column", (id, cx) => {
                      this.colDraft = { ...this.colDraft, approve_to: id };
                      cx.notify();
                    }),
                  ),
              )
              .child(
                v_flex()
                  .flex_none()
                  .gap(6)
                  .child(div().text_size(TEXT.xs).text_color(k.dim).child("When sent back →"))
                  .child(
                    targetChips("bd-cs-bnc", draft.bounce_to, "First working", (id, cx) => {
                      this.colDraft = { ...this.colDraft, bounce_to: id };
                      cx.notify();
                    }),
                  ),
              )
              .child(
                v_flex()
                  .flex_none()
                  .gap(6)
                  .child(div().text_size(TEXT.xs).text_color(k.dim).child("On approve hook"))
                  .child(
                    h_flex()
                      .gap(4)
                      .flex_wrap()
                      .children(
                        GATE_HOOKS.map((gh) => {
                          const currentHook = draft.gate_hook || "none";
                          const on = currentHook === gh.id;
                          return h_flex()
                            .id(`bd-cs-hook-${gh.id}`)
                            .h(24)
                            .px(8)
                            .items_center()
                            .rounded(4)
                            .cursor_pointer()
                            .bg(on ? k.raised : s.field)
                            .text_size(TEXT.xs)
                            .text_color(on ? k.fg : k.dim)
                            .hover((st) => st.bg(k.hover).text_color(k.fg))
                            .on_click((_e, cx) => {
                              this.colDraft = { ...this.colDraft, gate_hook: gh.id };
                              cx.notify();
                            })
                            .child(gh.label);
                        }),
                      ),
                  ),
              ),
          )
          .child(this.renderInspectorSectionHeader("Guards", false, k, s))
          .child(
            v_flex()
              .flex_none()
              .gap(2)
              .child(
                guardRow("bd-cs-diff", "Reviewer ≠ writer model", Boolean(draft.diff_last_writer), (_e, cx) => {
                  this.colDraft = { ...this.colDraft, diff_last_writer: !this.colDraft.diff_last_writer };
                  cx.notify();
                }),
              )
              .child(
                guardRow("bd-cs-heavy", "Heavy build lock (1 per machine)", Boolean(draft.heavy_lock), (_e, cx) => {
                  this.colDraft = { ...this.colDraft, heavy_lock: !this.colDraft.heavy_lock };
                  cx.notify();
                }),
              )
              .child(
                guardRow("bd-cs-ios", "Requires iOS simulator (ios-sim)", draft.requires_capability === "ios-sim", (_e, cx) => {
                  this.colDraft = {
                    ...this.colDraft,
                    requires_capability: this.colDraft.requires_capability === "ios-sim" ? null : "ios-sim",
                  };
                  cx.notify();
                }),
              )
              .child(
                guardRow("bd-cs-ddl", "Schema / DDL single-writer lock", Boolean(draft.ddl_lock), (_e, cx) => {
                  this.colDraft = { ...this.colDraft, ddl_lock: !this.colDraft.ddl_lock };
                  cx.notify();
                }),
              ),
          )
          .child(this.renderInspectorSectionHeader("Playbook", false, k, s))
          .child(fieldInput(this.colPlaybookInput, k, s, { flex: false }))
          .child(
            h_flex()
              .flex_none()
              .pt(12)
              .gap(6)
              .items_center()
              .child(
                Button(
                  "bd-cs-save",
                  {
                    label: "Save",
                    variant: "primary",
                    onClick: (_e, cx) => this.saveColumnSettings(ws, cx),
                  },
                  k,
                ),
              )
              .child(
                Button(
                  "bd-cs-cancel",
                  {
                    label: "Cancel",
                    variant: "ghost",
                    onClick: (_e, cx) => {
                      this.colDraft = null;
                      this.colEditWsId = null;
                      cx.notify();
                    },
                  },
                  k,
                ),
              )
              .child(div().flex_1())
              .when(canDelete, (h) =>
                h.child(
                  Button(
                    "bd-cs-delete",
                    {
                      label: "Delete",
                      variant: "danger",
                      onClick: (_e, cx) => this.deleteEditingCol(ws, cx),
                    },
                    k,
                  ),
                ),
              ),
          ),
      );
  }

  renderBatchPlanner(ws, k, s, cx) {
    const items = parsePlanLinesToBatch(this.planBatchInput.value());
    const countLabel = items.length === 1 ? "Create 1 card" : `Create ${items.length} cards`;

    return v_flex()
      .id("bd-plan-panel")
      .w(400)
      .flex_none()
      .h_full()
      .min_h(0)
      .overflow_hidden()
      .border_l_1()
      .border_color(s.line)
      .bg(s.canvas)
      .child(
        v_flex()
          .flex_none()
          .px(16)
          .pt(14)
          .pb(12)
          .gap(8)
          .child(
            h_flex()
              .gap(8)
              .items_center()
              .child(SquareMark(workspaceColor(ws), 8))
              .child(div().flex_1().truncate().text_size(TEXT.xs).text_color(k.dim).child(`Plan & Split · ${ws.name}`))
              .child(
                Button(
                  "bd-plan-close",
                  {
                    icon: "x",
                    variant: "ghost",
                    size: "icon-sm",
                    tooltip: "Close planner",
                    onClick: (_e, cx) => {
                      this.planningForWsId = null;
                      cx.notify();
                    },
                  },
                  k,
                ),
              ),
          )
          .child(div().text_size(TEXT.lg).font_medium().text_color(k.fg).child(`Plan & Split · ${ws.name}`)),
      )
      .child(
        v_flex()
          .id("bd-plan-body")
          .flex_1()
          .w_full()
          .min_h(0)
          .px(16)
          .pb(20)
          .gap(12)
          .overflow_y_scrollbar()
          .child(
            div()
              .flex_none()
              .text_size(TEXT.xs)
              .text_color(k.muted)
              .line_height(1.45)
              .whitespace_normal()
              .child("One task per line. Optional: [scope1, scope2] (needs: ID) or prefix ! for high priority."),
          )
          .child(
            v_flex()
              .flex_none()
              .p(8)
              .rounded(8)
              .bg(s.field)
              .border_1()
              .border_color(s.cardLine)
              .child(Textarea.new(this.planBatchInput).w_full().h(136).text_size(TEXT.sm).text_color(k.fg)),
          )
          .child(
            h_flex()
              .flex_none()
              .gap(8)
              .items_center()
              .child(
                Button(
                  "bd-plan-create",
                  {
                    label: this.busy?.startsWith("Create") ? "Creating…" : items.length ? countLabel : "Create cards",
                    icon: "plus",
                    variant: "primary",
                    disabled: !items.length || Boolean(this.busy),
                    onClick: (_e, cx) => this.submitPlanBatch(ws, items, cx),
                  },
                  k,
                ),
              )
              .child(
                Button(
                  "bd-plan-grill",
                  {
                    label: "Start /grill-me session",
                    icon: "sparkles",
                    variant: "secondary",
                    tooltip: "Launch an agent tab to interview you and split tasks via flightdeck board batch",
                    onClick: (_e, cx) => this.startGrillMeSession(ws, cx),
                  },
                  k,
                ),
              ),
          )
          .child(
            h_flex()
              .flex_none()
              .pt(8)
              .border_t_1()
              .border_color(s.lineSoft)
              .gap(6)
              .items_center()
              .child(div().text_size(TEXT.xs).font_medium().text_color(k.muted).child("Preview"))
              .child(div().text_size(TEXT.xs).text_color(k.dim).child(String(items.length)))
              .when(items.length >= 25, (h) => h.child(div().text_size(TEXT.xs).text_color(k.working).child("· max 25"))),
          )
          .when(!items.length, (v) =>
            v.child(
              div()
                .flex_none()
                .py(12)
                .text_size(TEXT.xs)
                .text_color(k.dim)
                .child("Type or paste task lines above to preview cards"),
            ),
          )
          .when(items.length > 0, (v) =>
            v.child(
              v_flex()
                .flex_none()
                .gap(6)
                .children(
                  items.map((item, idx) => {
                    const metaParts = [
                      item.scopes.length ? item.scopes.join(", ") : null,
                      item.needs.length ? `needs ${item.needs.join(", ")}` : null,
                    ].filter(Boolean);
                    return h_flex()
                      .id(`bd-plan-item-${idx}`)
                      .flex_none()
                      .px(10)
                      .py(8)
                      .gap(8)
                      .items_start()
                      .rounded(8)
                      .bg(s.card)
                      .border_1()
                      .border_color(s.lineSoft)
                      .child(div().pt(4).child(Dot(item.priority > 0 ? k.working : k.dim, 6, item.priority === 0)))
                      .child(
                        v_flex()
                          .flex_1()
                          .min_w(0)
                          .gap(2)
                          .child(
                            div()
                              .text_size(TEXT.sm)
                              .font_medium()
                              .text_color(k.fg)
                              .whitespace_normal()
                              .child(item.title),
                          )
                          .when(metaParts.length > 0, (m) =>
                            m.child(div().text_size(TEXT.xs).text_color(k.dim).truncate().child(metaParts.join(" · "))),
                          ),
                      );
                  }),
                ),
            ),
          ),
      );
  }

  renderNeedsTopbar(workspaces, resolved, needsQueue, k, s, cx) {
    const { ctx, singleWs } = resolved;
    const grouped = groupWorkspaces(workspaces);
    const activeSeg = ctx.kind === "all" ? "all" : ctx.kind === "group" ? `group:${ctx.group}` : `ws:${singleWs?.id ?? ""}`;

    const items = [
      { id: "all", label: `All (${needsQueue.counts.allTotal})` },
      ...grouped.map(([g]) => ({
        id: `group:${g}`,
        label: `${g} (${needsQueue.counts.byGroup[g] ?? 0})`,
        dot: g.toLowerCase() === "company" ? s.company : s.personal,
      })),
      ...(singleWs ? [{ id: `ws:${singleWs.id}`, label: singleWs.name, square: workspaceColor(singleWs) }] : []),
    ];

    return h_flex()
      .flex_none()
      .h(48)
      .px(16)
      .gap(10)
      .items_center()
      .border_b_1()
      .border_color(s.line)
      .bg(s.canvas)
      .child(
        Button(
          "bd-ny-back",
          {
            label: "Board",
            icon: "kanban",
            variant: "ghost",
            onClick: (_e, cx) => {
              this.view = "board";
              cx.notify();
            },
          },
          k,
        ),
      )
      .child(div().text_size(TEXT.sm).text_color(k.dim).child("/"))
      .child(div().text_size(TEXT.base).font_medium().text_color(k.fg).child("Needs you"))
      .child(div().text_size(TEXT.xs).text_color(k.dim).child(String(needsQueue.counts.total)))
      .child(div().flex_1())
      .child(
        Segmented(
          "bd-ny-ctx",
          items,
          activeSeg,
          (id, cx) => {
            if (id === "all") this.applyContext({ kind: "all" }, cx);
            else if (id.startsWith("group:")) this.applyContext({ kind: "group", group: id.slice(6) }, cx);
            else if (id.startsWith("ws:")) this.applyContext({ kind: "ws", wsId: id.slice(3) }, cx);
          },
          k,
        ),
      );
  }

  renderNeedsBody(workspaces, needsQueue, k, s, cx) {
    const wsById = new Map(workspaces.map((w) => [w.id, w]));

    const openCard = (item, bounce = false) => (_e, cx) => {
      const { ctx } = getFocusState();
      if (!filterWorkspacesByContext(workspaces, ctx).some((w) => w.id === item.workspace_id)) {
        setFocusContext({ kind: "ws", wsId: item.workspace_id });
      }
      this.view = "board";
      this.selectedCard = { wsId: item.workspace_id, cardId: item.card_id };
      this.colDraft = null;
      this.colEditWsId = null;
      this.planningForWsId = null;
      this.bounceForKey = bounce ? cardKey(item.workspace_id, item.card_id) : null;
      if (bounce) this.bounceNote.focus();
      cx.notify();
    };

    const renderRow = (item, reason, actions) => {
      const ws = wsById.get(item.workspace_id) ?? { id: item.workspace_id, name: item.workspace_name, group: item.workspace_group };
      const grp = item.workspace_group || ws.group || "Personal";
      return h_flex()
        .id(`bd-ny-${item.workspace_id}-${item.card_id}`)
        .flex_none()
        .px(14)
        .py(12)
        .gap(12)
        .items_center()
        .rounded(8)
        .bg(s.card)
        .border_1()
        .border_color(s.cardLine)
        .hover((st) => st.bg(s.cardHover).border_color(s.cardLineHover))
        .child(SquareMark(workspaceColor(ws), 8))
        .child(
          v_flex()
            .flex_1()
            .min_w(0)
            .gap(3)
            .child(
              h_flex()
                .gap(8)
                .items_center()
                .child(div().min_w(0).truncate().text_size(TEXT.base).font_medium().text_color(k.fg).child(item.title))
                .child(Tag(grp, { tone: grp.toLowerCase() === "company" ? "blue" : "teal" }, k)),
            )
            .child(
              div()
                .truncate()
                .text_size(TEXT.xs)
                .text_color(k.dim)
                .child(`${item.workspace_name} · ${item.card_id} · ${reason}`),
            ),
        )
        .children(actions);
    };

    const sections = [
      {
        title: "Decide",
        dot: k.done,
        rows: needsQueue.decide.map((item) =>
          renderRow(
            item,
            `${item.col_name}${item.decision_options_count ? ` · ${item.decision_options_count} options` : " · pick option"}`,
            [
              Button(
                `bd-ny-dec-${item.workspace_id}-${item.card_id}`,
                {
                  label: "Decide",
                  iconRight: "chevron-right",
                  variant: "secondary",
                  size: "sm",
                  onClick: openCard(item, false),
                },
                k,
              ),
            ],
          ),
        ),
      },
      {
        title: "Approve",
        dot: k.done,
        rows: needsQueue.approve.map((item) => {
          const checkNote = item.checks_total > 0 ? ` · ${item.checks_ok} checks pass` : "";
          return renderRow(item, `${item.col_name}${checkNote}`, [
            Button(
              `bd-ny-open-${item.workspace_id}-${item.card_id}`,
              { label: "Open", variant: "ghost", size: "sm", onClick: openCard(item, false) },
              k,
            ),
            Button(
              `bd-ny-bnc-${item.workspace_id}-${item.card_id}`,
              { label: "Send back", variant: "ghost", size: "sm", onClick: openCard(item, true) },
              k,
            ),
            Button(
              `bd-ny-app-${item.workspace_id}-${item.card_id}`,
              {
                label: item.approve_label || "Approve",
                icon: "check",
                variant: "secondary",
                size: "sm",
                onClick: (_e, cx) => {
                  const ws = wsById.get(item.workspace_id);
                  const col = (ws?.columns ?? []).find((c) => c.id === item.col_id);
                  const args = { workspace_id: item.workspace_id, card_id: item.card_id };
                  if (col?.gate_hook && col.gate_hook !== "none") args.run_hook = true;
                  this.runAction(`Approve ${item.card_id}`, "board.approve_card", args, cx);
                },
              },
              k,
            ),
          ]);
        }),
      },
      {
        title: "Fix / Unblock",
        dot: k.error,
        rows: needsQueue.fix.map((item) => {
          const reason = item.hold_reason ? `On hold · ${item.hold_reason}` : "Checks outdated — new commits since review";
          return renderRow(item, reason, [
            Button(
              `bd-ny-fixopen-${item.workspace_id}-${item.card_id}`,
              { label: "Open", variant: "ghost", size: "sm", onClick: openCard(item, false) },
              k,
            ),
            item.stale_evidence
              ? Button(
                  `bd-ny-reval-${item.workspace_id}-${item.card_id}`,
                  {
                    label: "Mark checks current",
                    icon: "rotate-ccw",
                    variant: "secondary",
                    size: "sm",
                    onClick: (_e, cx) => this.revalidateCard(item.workspace_id, item.card_id, cx),
                  },
                  k,
                )
              : Button(
                  `bd-ny-resume-${item.workspace_id}-${item.card_id}`,
                  {
                    label: "Resume",
                    variant: "secondary",
                    size: "sm",
                    onClick: (_e, cx) => this.resumeCard(item.workspace_id, item.card_id, cx),
                  },
                  k,
                ),
          ]);
        }),
      },
    ].filter((sec) => sec.rows.length > 0);

    return v_flex()
      .id("bd-needs-body")
      .flex_1()
      .w_full()
      .min_h(0)
      .items_center()
      .px(24)
      .py(24)
      .overflow_y_scrollbar()
      .child(
        v_flex()
          .flex_none()
          .w(780)
          .max_w(780)
          .gap(6)
          .when(!sections.length, (v) =>
            v.child(
              v_flex()
                .flex_none()
                .py(72)
                .gap(8)
                .items_center()
                .child(Icon("circle-check", { size: 22, color: k.success }))
                .child(div().text_size(TEXT.lg).font_medium().text_color(k.fg).child("All clear"))
                .child(div().text_size(TEXT.sm).text_color(k.dim).child("Nothing is waiting on you in this view")),
            ),
          )
          .children(
            sections.flatMap((sec) => [
              h_flex()
                .flex_none()
                .pt(14)
                .pb(6)
                .px(4)
                .gap(8)
                .items_center()
                .child(Dot(sec.dot, 6))
                .child(div().text_size(TEXT.sm).font_medium().text_color(k.muted).child(sec.title))
                .child(div().text_size(TEXT.xs).text_color(k.dim).child(String(sec.rows.length))),
              ...sec.rows,
            ]),
          ),
      );
  }
}
