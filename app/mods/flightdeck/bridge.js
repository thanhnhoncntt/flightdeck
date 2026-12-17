import { shared, setShared, setBadge, exec, checking, run, openOverlay, spaces } from "herdr";
import { BellEngine, normalizeContext } from "./store.js";
import { runCli } from "./client.js";

const STATE_KEY = "flightdeck.bell.v1";
const CTX_KEY = "flightdeck.ctx.v1";

function loadPersisted(key) {
  try {
    const data = shared(key);
    return data && typeof data === "object" ? data : null;
  } catch {
    return null;
  }
}

export function getFocusState() {
  const cur = globalThis.__flightdeckCtx;
  const validCur =
    cur &&
    typeof cur === "object" &&
    cur.ctx &&
    typeof cur.ctx === "object" &&
    (cur.ctx.kind === "all" || cur.ctx.kind === "group" || cur.ctx.kind === "ws") &&
    typeof cur.followHerdr === "boolean";

  if (!validCur) {
    const src = loadPersisted(CTX_KEY) ?? cur ?? {};
    globalThis.__flightdeckCtx = {
      ctx: normalizeContext(src.ctx ?? src),
      followHerdr: typeof src.followHerdr === "boolean" ? src.followHerdr : true,
    };
  }
  return globalThis.__flightdeckCtx;
}

export function setFocusContext(nextCtx, { followHerdr = null } = {}) {
  const cur = getFocusState();
  const ctx = normalizeContext(nextCtx);
  const nextFollow = followHerdr !== null ? Boolean(followHerdr) : cur.followHerdr;
  const next = { ctx, followHerdr: nextFollow };
  globalThis.__flightdeckCtx = next;
  if (!checking()) {
    try {
      setShared(CTX_KEY, next);
    } catch {}
  }
  syncDockBadge();
  return next;
}

export function setFollowHerdr(enabled) {
  const cur = getFocusState();
  return setFocusContext(cur.ctx, { followHerdr: Boolean(enabled) });
}

export function focusLabelFor(ctx, workspaces = []) {
  const norm = normalizeContext(ctx);
  if (norm.kind === "all") return "All projects";
  if (norm.kind === "group") return `${norm.group} focus`;
  const ws = (workspaces ?? []).find((w) => w.id === norm.wsId);
  if (ws) return `${ws.group || "Personal"} · ${ws.name}`;
  return norm.wsId || "Workspace";
}

export function getBell() {
  const cur = globalThis.__flightdeckBell;
  if (!(cur instanceof BellEngine)) {
    const next = new BellEngine(cur?.snapshot?.() ?? loadPersisted(STATE_KEY) ?? {});
    if (cur?.prevAgents instanceof Map) next.prevAgents = new Map(cur.prevAgents);
    if (cur?.prevRoutines instanceof Map) next.prevRoutines = new Map(cur.prevRoutines);
    if (cur?.prevBoardGates instanceof Set) next.prevBoardGates = new Set(cur.prevBoardGates);
    if (cur?.seededAgents) next.seededAgents = true;
    if (cur?.seededRoutines) next.seededRoutines = true;
    if (cur?.seededBoard) next.seededBoard = true;
    globalThis.__flightdeckBell = next;
  }
  return globalThis.__flightdeckBell;
}

export function saveBell() {
  if (checking()) return;
  const bell = getBell();
  try {
    setShared(STATE_KEY, bell.snapshot());
  } catch {}
  syncDockBadge();
}

export function syncDockBadge() {
  if (checking()) return;
  const workspaces = globalThis.__flightdeckBoard?.workspaces ?? [];
  const { ctx } = getFocusState();
  const { unread } = getBell().countsForContext(workspaces, ctx);
  const text = unread > 0 ? String(unread) : null;
  if (globalThis.__flightdeckBadge === text) return;
  globalThis.__flightdeckBadge = text;
  try {
    setBadge(text);
  } catch {}
}

export function playSound(soundPath, volume = 75) {
  if (checking() || !soundPath) return;
  const vol = Math.max(0, Math.min(1, (Number(volume) || 0) / 100)).toFixed(2);
  exec("afplay", ["-v", vol, soundPath]).catch(() => {});
}

export function sendSystemAlert(item) {
  if (checking() || !item) return;
  const sub = item.machine ? `${item.spaceName} · ${item.machine}` : item.spaceName || "Flightdeck";
  runCli(["notify", "--title", item.title || "Flightdeck", "--body", item.detail || "", "--subtitle", sub]).catch(() => {});
}

export function deliverAll(deliveries) {
  for (const d of deliveries ?? []) {
    if (d.sound) playSound(d.soundPath, d.volume);
    if (d.system) sendSystemAlert(d.item);
  }
}

export function openTab(app, name) {
  const activeSpace = (spaces() ?? []).find((s) => s.active);
  const existing = (activeSpace?.tabs ?? []).find((t) => t.name === name);
  if (existing) {
    run("tab.select", { id: existing.id });
    return;
  }
  run("tab.new", { mod: "flightdeck", props: { app }, name });
}

export function openBoardCard(workspaceId, cardId) {
  globalThis.__flightdeckBoardJump = { workspaceId, cardId, view: "board" };
  openTab("board", "Board");
}

export function openBoardNeeds() {
  globalThis.__flightdeckBoardJump = { view: "needs" };
  openTab("board", "Board");
}

export function openBellPopover() {
  openOverlay({
    mod: "flightdeck",
    kind: "popup",
    width: 390,
    height: 500,
    props: { app: "bell", popup: true },
  });
}
