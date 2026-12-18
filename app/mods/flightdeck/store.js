export const BUILTIN_SOUNDS = [
  { label: "Glass (macOS)", path: "/System/Library/Sounds/Glass.aiff" },
  { label: "Ping (macOS)", path: "/System/Library/Sounds/Ping.aiff" },
  { label: "Pop (macOS)", path: "/System/Library/Sounds/Pop.aiff" },
  { label: "Hero (macOS)", path: "/System/Library/Sounds/Hero.aiff" },
  { label: "Submarine (macOS)", path: "/System/Library/Sounds/Submarine.aiff" },
  { label: "Funk (macOS)", path: "/System/Library/Sounds/Funk.aiff" },
];

export const DEFAULT_SETTINGS = {
  levels: {
    blocked: "system",
    done: "sound",
    error: "system",
    routine: "system",
    board: "system",
  },
  soundPath: "/System/Library/Sounds/Glass.aiff",
  volume: 75,
  mutedSpaces: [],
  mutedMachines: [],
};

const MAX_ITEMS = 80;
export const PANE_BLOCKED_DEBOUNCE_MS = 1500;
export const SUB_BLOCKED_DEBOUNCE_MS = 5000;

function blockedReason(term) {
  const r = term?.report;
  if (!r) return "";
  if (typeof r === "string") return r.trim();
  if (typeof r === "object") {
    return String(r.reason ?? r.kind ?? r.detail ?? r.message ?? "").trim();
  }
  return "";
}

export function machineOf(address) {
  if (!address || typeof address !== "string") return null;
  const idx = address.indexOf("/");
  return idx > 0 ? address.slice(0, idx) : null;
}

export function normalizeStatus(raw) {
  if (raw === "error" || raw === "failed") return "error";
  if (raw === "working" || raw === "running") return "working";
  if (raw === "blocked" || raw === "waiting_approval") return "blocked";
  if (raw === "done" || raw === "ok") return "done";
  return "idle";
}

export function cleanTitle(raw, fallback = "") {
  const s = String(raw ?? "")
    .replace(/^(?:\[ [!.] \] |[✋⏳]\uFE0F?(?=\s)|[^\p{L}\p{N}\p{Ps}\p{Pi}~/])+/u, "")
    .trim();
  return s || fallback;
}

export function buildSwarmModel(agentsList = [], terminalsList = [], spacesList = [], machinesList = []) {
  const spaceById = new Map((spacesList ?? []).map((s) => [s.id, s]));
  const liveTerms = (terminalsList ?? []).filter((t) => t && t.state === "live" && t.address);
  const termByAddr = new Map(liveTerms.map((t) => [t.address, t]));
  const agentByAddr = new Map((agentsList ?? []).filter((a) => a?.address).map((a) => [a.address, a]));

  const kidsByParent = new Map();
  for (const t of liveTerms) {
    if (!t.parent) continue;
    const list = kidsByParent.get(t.parent) ?? [];
    list.push(t);
    kidsByParent.set(t.parent, list);
  }

  const buildChildren = (parentAddr, spaceName, machine, seen) => {
    const kids = kidsByParent.get(parentAddr) ?? [];
    return kids
      .filter((k) => !seen.has(k.address))
      .map((k) => {
        const nextSeen = new Set(seen);
        nextSeen.add(k.address);
        const asAgent = agentByAddr.get(k.address);
        const status = normalizeStatus(asAgent?.status ?? k.status);
        const title = cleanTitle(asAgent?.title || k.name || k.template || k.program?.name, k.address);
        const children = buildChildren(k.address, spaceName, machineOf(k.address) ?? machine, nextSeen);
        return {
          address: k.address,
          parent: parentAddr,
          title,
          program: k.program?.name ?? asAgent?.program?.name ?? k.template ?? "Sub-session",
          status,
          hasPane: Boolean(asAgent),
          machine: machineOf(k.address) ?? machine,
          spaceName,
          report: k.report ?? null,
          children,
        };
      });
  };

  const roots = [];
  for (const a of agentsList ?? []) {
    if (!a?.address) continue;
    const term = termByAddr.get(a.address);
    if (term?.parent && (agentByAddr.has(term.parent) || termByAddr.has(term.parent))) continue;
    const sp = spaceById.get(a.space);
    const machine = sp?.machine ?? machineOf(a.address);
    const spaceName = a.space_name || sp?.name || (machine ? `${machine}` : "Local");
    const seen = new Set([a.address]);
    const children = buildChildren(a.address, spaceName, machine, seen);
    const subCount = countNodes(children);
    roots.push({
      address: a.address,
      title: cleanTitle(a.tab_name && !/^\d+$/.test(a.tab_name) ? a.tab_name : a.title, a.address),
      program: a.program?.name ?? term?.program?.name ?? "Agent",
      status: normalizeStatus(a.status),
      spaceId: a.space ?? "",
      spaceName,
      tabId: a.tab ?? "",
      branch: sp?.branch ?? null,
      machine,
      focused: Boolean(a.focused),
      hasPane: true,
      subCount,
      children,
    });
  }

  const rank = { blocked: 4, error: 4, working: 3, done: 2, idle: 1 };
  roots.sort((a, b) => (rank[b.status] ?? 0) - (rank[a.status] ?? 0) || a.title.localeCompare(b.title));

  const machineNames = [
    ...new Set([
      ...(spacesList ?? []).map((s) => s.machine).filter(Boolean),
      ...(machinesList ?? []).map((m) => m?.name).filter(Boolean),
      ...roots.map((r) => r.machine).filter(Boolean),
    ]),
  ].sort();

  return { roots, spaces: spacesList ?? [], machines: machineNames };
}

function countNodes(nodes) {
  let n = 0;
  for (const node of nodes) n += 1 + countNodes(node.children ?? []);
  return n;
}

export function filterSwarmRoots(roots, scope, workspaces = [], ctx = null) {
  if (!scope || scope === "all") return roots;
  if (scope === "focus") {
    const norm = normalizeContext(ctx);
    if (norm.kind === "all") return roots;
    return roots.filter((r) => isSpaceInContext({ spaceName: r.spaceName, spaceId: r.spaceId }, workspaces, norm));
  }
  if (scope.startsWith("group:")) {
    const group = scope.slice("group:".length);
    return roots.filter((r) => isSpaceInContext({ spaceName: r.spaceName, spaceId: r.spaceId }, workspaces, { kind: "group", group }));
  }
  if (scope === "machine:local") return roots.filter((r) => !r.machine);
  if (scope.startsWith("machine:")) {
    const name = scope.slice("machine:".length);
    return roots.filter((r) => r.machine === name);
  }
  if (scope.startsWith("space:")) {
    const id = scope.slice("space:".length);
    return roots.filter((r) => r.spaceId === id);
  }
  return roots;
}

export function filterBoardCards(cards, scope) {
  const list = Array.isArray(cards) ? cards : [];
  if (!scope || scope === "all") return list;
  return list.filter((c) => Array.isArray(c?.scopes) && c.scopes.includes(scope));
}

const COMPANY_COLORS = ["#6ca4ff", "#b79be6", "#7c9cf5", "#9d8ce8", "#65b7f7"];
const PERSONAL_COLORS = ["#5bc4b8", "#e3c27a", "#78c2ad", "#e5a94c", "#74b9a8"];

export function normalizeContext(raw) {
  const c = raw?.ctx && typeof raw.ctx === "object" ? raw.ctx : raw;
  if (c && c.kind === "ws" && typeof c.wsId === "string" && c.wsId.trim()) {
    return { kind: "ws", wsId: c.wsId.trim() };
  }
  if (c && c.kind === "group" && typeof c.group === "string" && c.group.trim()) {
    return { kind: "group", group: c.group.trim() };
  }
  return { kind: "all" };
}

export function workspaceColor(ws) {
  if (ws?.color && typeof ws.color === "string" && ws.color.startsWith("#")) return ws.color;
  const key = String(ws?.id || ws?.name || "workspace");
  const isCompany = String(ws?.group || "").toLowerCase() === "company";
  const palette = isCompany ? COMPANY_COLORS : PERSONAL_COLORS;
  let hash = 0;
  for (let i = 0; i < key.length; i++) {
    hash = (hash * 31 + key.charCodeAt(i)) >>> 0;
  }
  return palette[hash % palette.length];
}

export function filterWorkspacesByContext(workspaces, ctx) {
  const list = Array.isArray(workspaces) ? workspaces : [];
  const norm = normalizeContext(ctx);
  if (norm.kind === "all") return list;
  if (norm.kind === "ws") return list.filter((w) => w?.id === norm.wsId);
  if (norm.kind === "group") {
    const target = norm.group.toLowerCase();
    return list.filter((w) => String(w?.group || "Personal").toLowerCase() === target);
  }
  return list;
}

function basenameOf(path) {
  if (!path || typeof path !== "string") return "";
  const cleaned = path.replace(/\/+$/, "");
  const idx = cleaned.lastIndexOf("/");
  return idx >= 0 ? cleaned.slice(idx + 1) : cleaned;
}

export function workspaceMatchesSpace(ws, space) {
  if (!ws || !space) return false;
  const wsRoot = String(ws.root || "").replace(/\/+$/, "");
  const spFolder = String(space.folder || "").replace(/\/+$/, "");
  if (wsRoot && spFolder && wsRoot === spFolder) return true;
  if (spFolder && Array.isArray(ws.checkouts) && ws.checkouts.length) {
    const spMachine = space.machine || machineOf(space.id) || null;
    const hit = ws.checkouts.some((c) => {
      if (!c) return false;
      const root = String(c.root || "").replace(/\/+$/, "");
      if (root !== spFolder) return false;
      return c.local ? !spMachine : !spMachine || spMachine === c.machine;
    });
    if (hit) return true;
  }
  const spName = String(space.name || "").trim().toLowerCase();
  if (!spName) return false;
  if (String(ws.id || "").toLowerCase() === spName) return true;
  if (String(ws.name || "").toLowerCase() === spName) return true;
  const base = basenameOf(wsRoot).toLowerCase();
  return Boolean(base && base === spName);
}

export function dedupeLocalSpaces(spacesList = []) {
  const byFolder = new Map();
  for (const sp of spacesList ?? []) {
    const mach = sp?.machine || machineOf(sp?.id) || null;
    if (mach || !sp?.folder) continue;
    const prev = byFolder.get(sp.folder);
    if (!prev || sp.active) byFolder.set(sp.folder, sp);
  }
  return [...byFolder.values()];
}

export function resolveRunFolder(plan, matchedSpace, ws, localMachineId = null) {
  const isRemote = Boolean(plan?.machine && plan.machine !== localMachineId);
  if (isRemote) {
    const pf = String(plan?.folder || "").replace(/\/+$/, "");
    const root = String(ws?.root || "").replace(/\/+$/, "");
    if (pf && pf !== root && !(root && pf.startsWith(`${root}/`))) return plan.folder;
    return matchedSpace?.folder || null;
  }
  return plan?.folder || ws?.root || matchedSpace?.folder || null;
}

function trimSlash(p) {
  return String(p ?? "").replace(/\/+$/, "");
}

function underFolder(path, root) {
  const a = trimSlash(path);
  const b = trimSlash(root);
  return Boolean(a && b && (a === b || a.startsWith(`${b}/`)));
}

export function planRunTarget(plan, ws, spacesList = [], localMachineId = null) {
  const machine = plan?.machine && plan.machine !== localMachineId ? String(plan.machine) : null;
  const isRemote = Boolean(machine);
  const checkouts = checkoutMachines(ws);
  const checkout = checkouts.find((m) => (isRemote ? m.machine === machine : m.local)) ?? null;
  const onMachine = (spacesList ?? []).filter((sp) => {
    const m = sp?.machine || machineOf(sp?.id) || null;
    return isRemote ? m === machine : !m;
  });

  let folder;
  if (isRemote) {
    const root = checkout?.root || "";
    folder = root ? (underFolder(plan?.folder, root) ? trimSlash(plan.folder) : trimSlash(root)) : null;
  } else {
    folder = plan?.folder || checkout?.root || ws?.root || null;
  }

  const roots = [checkout?.root, isRemote ? null : ws?.root].filter(Boolean).map(trimSlash);
  let space =
    onMachine.find((sp) => folder && trimSlash(sp.folder) === trimSlash(folder)) ??
    onMachine.find((sp) => roots.includes(trimSlash(sp.folder))) ??
    onMachine.find((sp) => roots.some((r) => underFolder(folder, sp.folder) && underFolder(sp.folder, r))) ??
    null;
  if (!space && (!isRemote || !checkout)) {
    space = onMachine.find((sp) => workspaceMatchesSpace(ws, sp)) ?? null;
  }
  if (isRemote && !folder) folder = space?.folder || null;

  return {
    isRemote,
    machine,
    folder: folder || null,
    spaceId: space?.id ?? null,
    command: isRemote && !space ? "space.new" : "tab.new",
  };
}

export function isSpaceInContext(spaceRef, workspaces = [], ctx = { kind: "all" }) {
  const norm = normalizeContext(ctx);
  if (norm.kind === "all") return true;

  const allWs = Array.isArray(workspaces) ? workspaces : [];
  const allowedWs = filterWorkspacesByContext(allWs, norm);
  const allowedIds = new Set(allowedWs.map((w) => w.id));

  if (spaceRef && typeof spaceRef === "object") {
    if (spaceRef.workspaceId) {
      if (allWs.length) return allowedIds.has(spaceRef.workspaceId);
      if (norm.kind === "ws") return spaceRef.workspaceId === norm.wsId;
    }
    if (typeof spaceRef.spaceId === "string" && spaceRef.spaceId.startsWith("board:")) {
      const wsId = spaceRef.spaceId.slice("board:".length);
      if (allWs.length) return allowedIds.has(wsId);
      if (norm.kind === "ws") return wsId === norm.wsId;
    }
    if (spaceRef.group && norm.kind === "group" && !spaceRef.workspaceId) {
      return String(spaceRef.group).toLowerCase() === norm.group.toLowerCase();
    }
    if (spaceRef.folder) {
      const folderMatch = allWs.find((w) => workspaceMatchesSpace(w, spaceRef));
      if (folderMatch) return allowedIds.has(folderMatch.id);
    }
    const name = spaceRef.spaceName || spaceRef.workspaceName || spaceRef.name || "";
    if (name) return isSpaceInContext(name, allWs, norm);
    if (spaceRef.group && norm.kind === "group") {
      return String(spaceRef.group).toLowerCase() === norm.group.toLowerCase();
    }
    return false;
  }

  const raw = String(spaceRef ?? "").trim();
  if (!raw) return false;
  if (raw.startsWith("board:")) {
    const wsId = raw.slice("board:".length);
    if (allWs.length) return allowedIds.has(wsId);
    return norm.kind === "ws" ? wsId === norm.wsId : false;
  }

  const needle = raw.toLowerCase();
  const matched = allWs.find(
    (w) =>
      String(w?.id || "").toLowerCase() === needle ||
      String(w?.name || "").toLowerCase() === needle ||
      basenameOf(w?.root).toLowerCase() === needle,
  );
  if (matched) return allowedIds.has(matched.id);

  if (norm.kind === "ws") return norm.wsId.toLowerCase() === needle;
  return false;
}

export function shortToolName(raw) {
  const s = String(raw ?? "").trim();
  if (!s) return "Agent";
  const lower = s.toLowerCase();
  if (lower.includes("claude")) return "Claude";
  if (lower.includes("codex") || lower.includes("openai")) return "Codex";
  if (lower.includes("antigravity") || lower === "agy") return "Antigravity";
  if (lower.includes("gemini")) return "Gemini";
  return s;
}

const cardIdReMemo = new Map();

function cardIdRegex(cardId) {
  let re = cardIdReMemo.get(cardId);
  if (!re) {
    const escaped = cardId.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    re = new RegExp(`(^|[^A-Za-z0-9])${escaped}([^A-Za-z0-9]|$)`, "i");
    if (cardIdReMemo.size > 2000) cardIdReMemo.clear();
    cardIdReMemo.set(cardId, re);
  }
  return re;
}

function matchesCardIdInText(text, cardId) {
  if (!text || !cardId || cardId.length < 3) return false;
  return cardIdRegex(cardId).test(String(text));
}

const liveIndexMemo = new WeakMap();

function liveIndex(agentsList, terminalsList) {
  const aKey = Array.isArray(agentsList) ? agentsList : null;
  const tKey = Array.isArray(terminalsList) ? terminalsList : null;
  if (aKey && tKey) {
    const hit = liveIndexMemo.get(aKey);
    if (hit && hit.t === tKey) return hit.idx;
  }
  const liveAgents = (agentsList ?? []).filter((a) => a?.address);
  const liveTerms = (terminalsList ?? []).filter((t) => t?.address && t.state !== "exited");
  const kidsByParent = new Map();
  for (const t of liveTerms) {
    if (!t.parent) continue;
    const list = kidsByParent.get(t.parent) ?? [];
    list.push(t);
    kidsByParent.set(t.parent, list);
  }
  const index = {
    liveAgents,
    liveTerms,
    agentByAddr: new Map(liveAgents.map((a) => [a.address, a])),
    termByAddr: new Map(liveTerms.map((t) => [t.address, t])),
    kidsByParent,
  };
  if (aKey && tKey) liveIndexMemo.set(aKey, { t: tKey, idx: index });
  return index;
}

export function resolveCardSubSessions(rootAddr, agentsList = [], terminalsList = []) {
  if (!rootAddr) return [];
  const { agentByAddr, kidsByParent } = liveIndex(agentsList, terminalsList);

  const out = [];
  const seen = new Set([rootAddr]);
  const walk = (parentAddr, depth) => {
    const kids = kidsByParent.get(parentAddr) ?? [];
    for (const k of kids) {
      if (seen.has(k.address)) continue;
      seen.add(k.address);
      const asAgent = agentByAddr.get(k.address);
      const status = normalizeStatus(asAgent?.status ?? k.status);
      const title = cleanTitle(
        asAgent?.pane_name ||
          (asAgent?.tab_name && !/^\d+$/.test(asAgent.tab_name) ? asAgent.tab_name : null) ||
          k.name ||
          asAgent?.title ||
          k.template ||
          k.program?.name,
        k.address,
      );
      const tool = shortToolName(k.program?.name || asAgent?.program?.name || asAgent?.app || k.template || "Sub-session");
      out.push({
        address: k.address,
        parent: parentAddr,
        depth,
        title,
        tool,
        machine: machineOf(k.address) || machineOf(parentAddr) || null,
        status,
        working: status === "working",
        blocked: status === "blocked" || status === "error",
        hasPane: Boolean(asAgent),
        since: asAgent?.since ?? k.since ?? null,
        report: k.report ?? null,
      });
      walk(k.address, depth + 1);
    }
  };

  walk(rootAddr, 1);
  return out;
}

function softTicketHit(text, tokens) {
  const t = String(text ?? "").toLowerCase();
  if (!t) return null;
  for (const tok of tokens) {
    if (tok.re1.test(t)) return tok.key;
    if (tok.re2 && tok.re2.test(t)) return tok.key;
  }
  return null;
}

function agentInWorkspace(agent, term, ws, spaceById) {
  if (!ws || !spaceById.size) return true;
  const sp = spaceById.get(agent?.space ?? term?.space);
  if (!sp) {
    const name = String(agent?.space_name ?? "").trim().toLowerCase();
    if (!name) return false;
    return name === String(ws.id ?? "").toLowerCase() || name === String(ws.name ?? "").toLowerCase();
  }
  const folder = String(sp.folder ?? "").replace(/\/+$/, "");
  if (!folder) return workspaceMatchesSpace(ws, sp);
  const spMachine = sp.machine || machineOf(sp.id) || null;
  const checkouts = Array.isArray(ws.checkouts) ? ws.checkouts : [];
  if (checkouts.length) {
    return checkouts.some((c) => {
      const root = String(c?.root ?? "").replace(/\/+$/, "");
      if (!root || !(folder === root || folder.startsWith(`${root}/`))) return false;
      return c.local ? !spMachine : spMachine === c.machine;
    });
  }
  const root = String(ws.root ?? "").replace(/\/+$/, "");
  if (root && (folder === root || folder.startsWith(`${root}/`))) return ws.remote_machine ? spMachine === ws.remote_machine : !spMachine;
  return !root && workspaceMatchesSpace(ws, sp);
}

function rootAncestor(addr, termByAddr, isOwned = null, agentByAddr = null) {
  let cur = addr;
  let owned = false;
  const seen = new Set();
  while (cur && !seen.has(cur)) {
    seen.add(cur);
    if (cur !== addr && isOwned && isOwned(cur)) owned = true;
    const t = termByAddr.get(cur);
    if (!t?.parent || !(termByAddr.has(t.parent) || agentByAddr?.has(t.parent))) break;
    cur = t.parent;
  }
  return { root: cur, owned };
}

const agentMemo = new WeakMap();

export function resolveActiveCardAgent(card, agentsList = [], terminalsList = [], opts = {}) {
  if (!card || typeof card !== "object") return null;
  const o = opts ?? {};
  const entries = agentMemo.get(card) ?? [];
  const ws = o.ws ?? null;
  const sp = o.spaces ?? null;
  const soft = o.soft ?? true;
  const ex = o.exclude ?? null;
  for (const e of entries) {
    if (e.a === agentsList && e.t === terminalsList && e.ws === ws && e.sp === sp && e.soft === soft && e.ex === ex) {
      return e.result;
    }
  }
  const result = resolveActiveCardAgentUncached(card, agentsList, terminalsList, o);
  const fresh = entries.filter((e) => e.a === agentsList && e.t === terminalsList).slice(-3);
  fresh.push({ a: agentsList, t: terminalsList, ws, sp, soft, ex, result });
  agentMemo.set(card, fresh);
  return result;
}

function resolveActiveCardAgentUncached(card, agentsList = [], terminalsList = [], opts = {}) {
  const { ws = null, spaces: spacesList = [], soft = true, exclude = null } = opts ?? {};
  const { liveAgents, liveTerms, agentByAddr, termByAddr } = liveIndex(agentsList, terminalsList);

  const fromLive = (agent, term) => {
    const address = agent?.address ?? term?.address;
    const rawStatus = agent?.status ?? term?.status ?? "idle";
    const status = normalizeStatus(rawStatus);
    const name = cleanTitle(
      agent?.pane_name ||
        (agent?.tab_name && !/^\d+$/.test(agent.tab_name) ? agent.tab_name : null) ||
        term?.name ||
        agent?.title ||
        term?.template,
      address,
    );
    const tool = shortToolName(agent?.program?.name || agent?.app || term?.program?.name || card.last_writer_model);
    const machine = machineOf(address) || card.owner_machine || null;
    const subSessions = resolveCardSubSessions(address, agentsList, terminalsList);
    return {
      address,
      name,
      tool,
      machine,
      status,
      working: status === "working",
      blocked: status === "blocked" || status === "error",
      since: agent?.since ?? term?.since ?? null,
      hasPane: Boolean(agent),
      live: true,
      subSessions,
      subCount: subSessions.length,
      subWorkingCount: subSessions.filter((s) => s.working).length,
      subBlockedCount: subSessions.filter((s) => s.blocked).length,
    };
  };

  const tracks = Array.isArray(card.tracks) ? card.tracks : [];
  const candidateAddrs = [
    ...tracks.map((t) => t?.terminal).filter(Boolean),
    ...(card.agent?.terminal ? [card.agent.terminal] : []),
  ];

  for (const addr of candidateAddrs) {
    const a = agentByAddr.get(addr);
    const t = termByAddr.get(addr);
    if (a || t) return fromLive(a, t);
  }

  for (const addr of candidateAddrs) {
    const needle = String(addr).trim().toLowerCase();
    const a = liveAgents.find(
      (x) =>
        String(x.tab_name || "").trim().toLowerCase() === needle ||
        String(x.pane_name || "").trim().toLowerCase() === needle ||
        cleanTitle(x.title).toLowerCase() === needle,
    );
    if (a) return fromLive(a, termByAddr.get(a.address));
    const t = liveTerms.find((x) => String(x.name || "").trim().toLowerCase() === needle);
    if (t) return fromLive(agentByAddr.get(t.address), t);
  }

  const branches = new Set(tracks.map((t) => String(t?.branch || "").trim()).filter(Boolean));
  if (branches.size) {
    const t = liveTerms.find((x) => x.branch && branches.has(String(x.branch).trim()));
    if (t) return fromLive(agentByAddr.get(t.address), t);
  }

  const byIdAgent = liveAgents.find(
    (x) => matchesCardIdInText(x.tab_name, card.id) || matchesCardIdInText(x.pane_name, card.id) || matchesCardIdInText(x.title, card.id),
  );
  if (byIdAgent) return fromLive(byIdAgent, termByAddr.get(byIdAgent.address));

  const byIdTerm = liveTerms.find((x) => matchesCardIdInText(x.name, card.id));
  if (byIdTerm) return fromLive(agentByAddr.get(byIdTerm.address), byIdTerm);

  const tickets = soft ? extractTicketTokens(card.title) : [];
  if (tickets.length) {
    const spaceById = new Map((spacesList ?? []).filter((s) => s?.id).map((s) => [s.id, s]));
    const skip = (addr) => Boolean(exclude && exclude.has(addr));
    for (const a of liveAgents) {
      if (skip(a.address)) continue;
      const term = termByAddr.get(a.address);
      if (term?.parent) continue;
      if (!agentInWorkspace(a, term, ws, spaceById)) continue;
      const hit =
        softTicketHit(a.tab_name, tickets) ||
        softTicketHit(a.pane_name, tickets) ||
        softTicketHit(a.name, tickets) ||
        softTicketHit(a.title, tickets);
      if (hit) return { ...fromLive(a, term), softMatched: true, matchedTicket: hit };
    }
    for (const t of liveTerms) {
      if (skip(t.address) || t.parent || agentByAddr.has(t.address)) continue;
      if (!agentInWorkspace(null, t, ws, spaceById)) continue;
      const hit = softTicketHit(t.name, tickets) || softTicketHit(t.title, tickets);
      if (hit) return { ...fromLive(null, t), softMatched: true, matchedTicket: hit };
    }
    // Workers spawned by a lead (`agy-bl263b-r` under t112) are hc children: scope them by their root
    // ancestor's space and never claim a subtree already owned by an explicitly linked session.
    for (const t of liveTerms) {
      if (!t.parent || skip(t.address)) continue;
      const anc = rootAncestor(t.address, termByAddr, skip, agentByAddr);
      if (anc.owned) continue;
      if (!agentInWorkspace(agentByAddr.get(anc.root) ?? null, termByAddr.get(anc.root), ws, spaceById)) continue;
      const a = agentByAddr.get(t.address);
      const hit =
        softTicketHit(a?.tab_name, tickets) ||
        softTicketHit(a?.pane_name, tickets) ||
        softTicketHit(t.name, tickets) ||
        softTicketHit(a?.title, tickets) ||
        softTicketHit(t.title, tickets);
      if (hit) return { ...fromLive(a, t), softMatched: true, matchedTicket: hit };
    }
  }

  const fallbackTrack = tracks.find((t) => t?.terminal);
  if (fallbackTrack) {
    const st = String(fallbackTrack.status || "").toLowerCase();
    const working = st === "working" || st === "running" || st === "active";
    const status = working ? "working" : st === "done" || st === "merged" || st === "ok" ? "done" : "idle";
    return {
      address: fallbackTrack.terminal,
      name: cleanTitle(fallbackTrack.terminal, fallbackTrack.terminal),
      tool: shortToolName(card.last_writer_model),
      machine: card.owner_machine || machineOf(fallbackTrack.terminal) || null,
      status,
      working,
      since: null,
      hasPane: false,
      live: false,
      blocked: false,
      subSessions: [],
      subCount: 0,
      subWorkingCount: 0,
      subBlockedCount: 0,
    };
  }

  return null;
}

function flattenSubNodes(nodes = [], depth = 1, out = []) {
  for (const node of nodes ?? []) {
    const blocked = node.status === "blocked" || node.status === "error";
    out.push({
      address: node.address,
      parent: node.parent,
      depth,
      title: node.title,
      tool: shortToolName(node.program),
      machine: node.machine ?? null,
      status: node.status,
      working: node.status === "working",
      blocked,
      hasPane: Boolean(node.hasPane),
      report: node.report ?? null,
    });
    if (node.children?.length) flattenSubNodes(node.children, depth + 1, out);
  }
  return out;
}

export function findUnlinkedLiveSessions(
  workspaces = [],
  ctx = { kind: "all" },
  agentsList = [],
  terminalsList = [],
  spacesList = [],
) {
  const allWs = Array.isArray(workspaces) ? workspaces : [];
  const norm = normalizeContext(ctx);
  const linkedAddrs = new Set();

  const explicitAddrs = new Set();
  for (const ws of allWs) {
    for (const card of ws.cards ?? []) {
      for (const tr of card.tracks ?? []) {
        if (tr?.terminal) explicitAddrs.add(tr.terminal);
      }
      if (card.agent?.terminal) explicitAddrs.add(card.agent.terminal);
    }
  }
  for (const addr of explicitAddrs) linkedAddrs.add(addr);

  for (const ws of allWs) {
    const colKind = new Map((ws.columns ?? []).map((c) => [c.id, c.kind]));
    for (const card of ws.cards ?? []) {
      const active = resolveActiveCardAgent(card, agentsList, terminalsList, {
        ws,
        spaces: spacesList,
        soft: colKind.get(card.col) !== "done",
        exclude: explicitAddrs,
      });
      if (active?.address) {
        linkedAddrs.add(active.address);
        for (const sub of active.subSessions ?? []) linkedAddrs.add(sub.address);
      }
    }
  }

  const spaceById = new Map((spacesList ?? []).map((s) => [s.id, s]));
  const model = buildSwarmModel(agentsList, terminalsList, spacesList);
  const items = [];

  for (const root of model.roots) {
    if (!root?.address || linkedAddrs.has(root.address)) continue;
    const sp = spaceById.get(root.spaceId) ?? null;
    if (
      norm.kind !== "all" &&
      !isSpaceInContext({ spaceName: root.spaceName, folder: sp?.folder }, allWs, norm)
    ) {
      continue;
    }

    const matchedWs =
      (sp && allWs.find((w) => workspaceMatchesSpace(w, sp))) ||
      allWs.find((w) => {
        const needle = String(root.spaceName || "").trim().toLowerCase();
        if (!needle) return false;
        return (
          String(w.id || "").toLowerCase() === needle ||
          String(w.name || "").toLowerCase() === needle ||
          basenameOf(w.root).toLowerCase() === needle
        );
      }) ||
      null;

    const subSessions = flattenSubNodes(root.children ?? []);
    const blocked = root.status === "blocked" || root.status === "error";
    const subBlockedCount = subSessions.filter((s) => s.blocked).length;
    const subWorkingCount = subSessions.filter((s) => s.working).length;

    items.push({
      address: root.address,
      title: root.title,
      tool: shortToolName(root.program),
      program: root.program,
      status: root.status,
      working: root.status === "working",
      blocked,
      spaceId: root.spaceId,
      spaceName: root.spaceName,
      machine: root.machine ?? null,
      tabId: root.tabId,
      hasPane: Boolean(root.hasPane),
      subSessions,
      subCount: subSessions.length,
      subBlockedCount,
      subWorkingCount,
      matchedWorkspaceId: matchedWs?.id ?? null,
      matchedWorkspaceName: matchedWs?.name ?? null,
    });
  }

  const score = (s) => {
    if (s.blocked || s.subBlockedCount > 0) return 4;
    if (s.working || s.subWorkingCount > 0) return 3;
    if (s.status === "done") return 2;
    return 1;
  };
  items.sort((a, b) => score(b) - score(a) || a.title.localeCompare(b.title));
  return items;
}

const MAX_GRAPH_DEPTH = 8;

export function explicitCardTerminals(workspaces = []) {
  const out = new Set();
  for (const ws of workspaces ?? []) {
    for (const card of ws?.cards ?? []) {
      for (const tr of card?.tracks ?? []) if (tr?.terminal) out.add(tr.terminal);
      if (card?.agent?.terminal) out.add(card.agent.terminal);
    }
  }
  return out;
}

function graphLiveNode(addr, idx, extra = null) {
  const a = idx.agentByAddr.get(addr);
  const t = idx.termByAddr.get(addr);
  const status = normalizeStatus(a?.status ?? t?.status);
  const name = cleanTitle(
    a?.pane_name || (a?.tab_name && !/^\d+$/.test(a.tab_name) ? a.tab_name : null) || t?.name || a?.title || t?.template || t?.program?.name,
    addr,
  );
  const program = a?.program?.name ?? t?.program?.name ?? a?.app ?? t?.template ?? null;
  return {
    address: addr,
    name,
    tool: shortToolName(program || ""),
    program,
    machine: machineOf(addr),
    status,
    working: status === "working",
    blocked: status === "blocked" || status === "error",
    live: Boolean(a || t),
    hasPane: Boolean(a),
    since: a?.since ?? t?.since ?? null,
    children: [],
    ...(extra ?? {}),
  };
}

function graphChildTree(parentAddr, idx, seen, depth = 1, prune = null) {
  if (depth > MAX_GRAPH_DEPTH) return [];
  const out = [];
  for (const k of idx.kidsByParent.get(parentAddr) ?? []) {
    if (seen.has(k.address)) continue;
    seen.add(k.address);
    if (prune && prune.has(k.address)) continue;
    const node = graphLiveNode(k.address, idx, { parent: parentAddr, depth, kind: "sub" });
    node.children = graphChildTree(k.address, idx, seen, depth + 1, prune);
    out.push(node);
  }
  return out;
}

function eachGraphNode(nodes, fn, seen = new Set()) {
  for (const n of nodes ?? []) {
    if (!n?.address || seen.has(n.address)) continue;
    seen.add(n.address);
    fn(n);
    eachGraphNode(n.children, fn, seen);
  }
}

function anyGraphNode(nodes, pred) {
  let hit = false;
  eachGraphNode(nodes, (n) => {
    if (!hit && pred(n)) hit = true;
  });
  return hit;
}

function trackNodeStatus(track) {
  const st = String(track?.status || "").toLowerCase();
  if (st === "done" || st === "merged" || st === "ok") return "done";
  if (st === "failed" || st === "error") return "error";
  return "idle";
}

const EMPTY_STATS = { liveWorkers: 0, linkedCards: 0, gateCount: 0, askCount: 0, unlinkedCount: 0, queuedCount: 0, doneCount: 0 };

const graphMemo = new WeakMap();

export function buildWorkspaceGraph(ws, agentsList = [], terminalsList = [], spacesList = [], opts = {}) {
  if (!ws || typeof ws !== "object") {
    return { root: null, branches: [], unlinked: [], queuedCards: [], doneCards: [], stats: { ...EMPTY_STATS } };
  }
  const o = opts ?? {};
  const showAll = Boolean(o.showAllCards);
  const hideDone = o.hideDone !== false;
  const explicit = o.explicit ?? null;
  const hit = graphMemo.get(ws);
  if (
    hit &&
    hit.a === agentsList &&
    hit.t === terminalsList &&
    hit.sp === spacesList &&
    hit.showAll === showAll &&
    hit.hideDone === hideDone &&
    hit.ex === explicit
  ) {
    return hit.result;
  }
  const result = buildWorkspaceGraphUncached(ws, agentsList, terminalsList, spacesList, {
    showAll,
    hideDone,
    explicit: explicit ?? explicitCardTerminals(o.workspaces ?? [ws]),
  });
  graphMemo.set(ws, { a: agentsList, t: terminalsList, sp: spacesList, showAll, hideDone, ex: explicit, result });
  return result;
}

function buildWorkspaceGraphUncached(ws, agentsList, terminalsList, spacesList, { showAll, hideDone, explicit }) {
  const idx = liveIndex(agentsList, terminalsList);
  const spaceById = new Map((spacesList ?? []).filter((s) => s?.id).map((s) => [s.id, s]));
  const columns = Array.isArray(ws.columns) ? ws.columns : [];
  const colById = new Map(columns.map((c) => [c.id, c]));
  const cards = (Array.isArray(ws.cards) ? ws.cards : []).filter((c) => c && typeof c === "object" && c.id);
  const cardById = new Map(cards.map((c) => [c.id, c]));
  const mode = orchestrationModeOf(ws);

  const overlapsByCard = new Map();
  for (const ov of ws.overlaps ?? []) {
    const ids = Array.isArray(ov?.cards) ? ov.cards : [];
    for (const id of ids) {
      const list = overlapsByCard.get(id) ?? [];
      for (const other of ids) if (other !== id && !list.includes(other)) list.push(other);
      overlapsByCard.set(id, list);
    }
  }

  const wsRoots = [];
  for (const a of idx.liveAgents) {
    const t = idx.termByAddr.get(a.address);
    if (t?.parent && (idx.agentByAddr.has(t.parent) || idx.termByAddr.has(t.parent))) continue;
    if (agentInWorkspace(a, t, ws, spaceById)) wsRoots.push(a.address);
  }

  const unreadEvents = Math.max(0, Number(ws.coordinator_unread ?? ws.coord_unread ?? 0) || 0);
  const coordAddr = String(ws.coordinator_terminal ?? "").trim() || null;
  let root;
  if (coordAddr) {
    const n = graphLiveNode(coordAddr, idx);
    root = { ...n, kind: "coordinator", label: "Coordinator", title: n.live ? n.name : coordAddr };
  } else {
    let best = null;
    let bestKids = 0;
    for (const addr of wsRoots) {
      const kids = (idx.kidsByParent.get(addr) ?? []).length;
      if (kids > bestKids) {
        best = addr;
        bestKids = kids;
      }
    }
    if (best) {
      const n = graphLiveNode(best, idx);
      root = { ...n, kind: "detected-lead", label: "Detected lead", title: n.name };
    } else {
      root = {
        address: null,
        name: ws.name || ws.id,
        title: ws.name || ws.id,
        kind: "hub",
        label: ws.name || ws.id,
        subtitle: modeMeta(mode).label,
        live: false,
        status: "idle",
        machine: ws.remote_machine || null,
        hasPane: false,
        children: [],
      };
    }
  }
  root.mode = mode;
  root.modeLabel = modeMeta(mode).label;
  root.unreadEvents = unreadEvents;
  const leadAddr = root.address;

  const resolved = cards.map((card, order) => {
    const col = colById.get(card.col) ?? null;
    const kind = col?.kind ?? "queue";
    const isDone = kind === "done";
    let active = isDone
      ? null
      : resolveActiveCardAgent(card, agentsList, terminalsList, { ws, spaces: spacesList, soft: true, exclude: explicit });
    if (active?.softMatched && active.address === leadAddr) active = null;
    return { card, col, kind, isDone, order, active };
  });

  // One live session belongs to one card: explicit tracks first, then soft matches in board order.
  const claimed = new Set(explicit);
  for (const r of resolved) {
    if (r.active?.live && !r.active.softMatched) claimed.add(r.active.address);
  }
  for (const r of resolved) {
    if (!r.active?.softMatched) continue;
    if (claimed.has(r.active.address)) r.active = null;
    else claimed.add(r.active.address);
  }

  const linked = new Set(explicit);
  const entries = resolved.map((r) => {
    const { card, col, kind, isDone, order, active } = r;
    const workers = [];
    const seenW = new Set();
    const subSeen = (addr) => new Set([addr, ...(leadAddr ? [leadAddr] : [])]);
    const pushLive = (addr, extra) => {
      if (!addr || seenW.has(addr)) return;
      seenW.add(addr);
      const node = graphLiveNode(addr, idx, extra);
      if (node.live) node.children = graphChildTree(addr, idx, subSeen(addr));
      workers.push(node);
    };

    const subLead = typeof card.sub_coordinator_terminal === "string" ? card.sub_coordinator_terminal.trim() : "";
    if (subLead) pushLive(subLead, { kind: "sub-coordinator", label: "Sub-lead" });

    let borrowed = false;
    for (const tr of orderTracks(card.tracks)) {
      if (!tr?.terminal) continue;
      const trackLabel = compactScope(tr.label || tr.repo) || null;
      let addr = tr.terminal;
      const liveHere = idx.agentByAddr.has(addr) || idx.termByAddr.has(addr);
      if (!liveHere && !borrowed && active?.live && !active.softMatched && !seenW.has(active.address)) {
        addr = active.address;
        borrowed = true;
      }
      if (seenW.has(addr)) continue;
      pushLive(addr, { kind: "track", trackLabel, trackStatus: tr.status ?? null });
      const node = workers[workers.length - 1];
      if (node && !node.live) {
        node.status = trackNodeStatus(tr);
        node.working = false;
        node.blocked = node.status === "error";
      }
    }
    if (active?.live && !seenW.has(active.address)) {
      pushLive(active.address, {
        kind: active.softMatched ? "soft" : "matched",
        softMatched: Boolean(active.softMatched),
        matchedTicket: active.matchedTicket ?? null,
      });
    }
    if (!isDone) eachGraphNode(workers, (n) => n.live && linked.add(n.address));

    const hold = (typeof card.hold_reason === "string" ? card.hold_reason.trim() : card.hold_reason) || null;
    const pendingAsks = isDone ? 0 : openAsks(card).length;
    const pendingDecisions = isDone ? 0 : countPendingDecisions(card);
    const stale = !isDone && Boolean(card.stale_evidence);
    const hasHold = !isDone && Boolean(hold);
    const anyLive = workers.some((w) => w.live);
    const working = anyGraphNode(workers, (n) => n.live && n.working);
    const blocked = anyGraphNode(workers, (n) => n.live && n.blocked);
    const needs = (Array.isArray(card.needs) ? card.needs : []).filter((id) => {
      const dep = cardById.get(id);
      return Boolean(dep) && colById.get(dep.col)?.kind !== "done";
    });
    const overlaps = isDone ? [] : (overlapsByCard.get(card.id) ?? []);
    const reported = kind === "active" && !working && hasPoSummary(card);

    let edgeLabel = null;
    let edgeTone = null;
    if (pendingAsks > 0 || blocked) [edgeLabel, edgeTone] = ["ask", "red"];
    else if (hasHold) [edgeLabel, edgeTone] = ["held", "red"];
    else if (stale) [edgeLabel, edgeTone] = ["stale", "amber"];
    else if (working) [edgeLabel, edgeTone] = ["working", "working"];
    else if (kind === "gate") [edgeLabel, edgeTone] = ["gate", "blue"];
    else if (reported) [edgeLabel, edgeTone] = ["reported", "green"];
    else if (needs.length && !isDone) [edgeLabel, edgeTone] = [`needs ${needs[0]}`, "muted"];

    const important = kind === "active" || kind === "gate" || anyLive || pendingAsks > 0 || hasHold || stale;
    let rank = 3;
    if (isDone) rank = 4;
    else if (working) rank = 0;
    else if (pendingAsks > 0 || blocked || hasHold || stale || pendingDecisions > 0 || kind === "gate") rank = 1;
    else if (kind === "active" || anyLive) rank = 2;

    return {
      card,
      col,
      colKind: kind,
      order,
      rank,
      presentation: formatCardPresentation(card),
      edgeLabel,
      edgeTone,
      workers,
      childBranches: [],
      needs,
      overlaps,
      pendingAsks,
      pendingDecisions,
      hasHold,
      holdReason: hold,
      stale,
      working,
      blocked,
      live: anyLive,
      isDone,
      placement: isDone ? (hideDone ? "done" : "branch") : important || showAll ? "branch" : "queued",
    };
  });

  const byId = new Map(entries.map((e) => [e.card.id, e]));
  const nestedUnder = (e) => {
    const pid = typeof e.card.parent_card_id === "string" ? e.card.parent_card_id.trim() : "";
    if (!pid || pid === e.card.id) return null;
    const parent = byId.get(pid);
    if (!parent || parent.placement !== "branch") return null;
    const seen = new Set([e.card.id]);
    let cur = parent;
    while (cur) {
      if (seen.has(cur.card.id)) return null;
      seen.add(cur.card.id);
      const next = typeof cur.card.parent_card_id === "string" ? cur.card.parent_card_id.trim() : "";
      cur = next ? byId.get(next) : null;
    }
    return parent;
  };
  const sortBranches = (list) => list.sort((a, b) => a.rank - b.rank || a.order - b.order);
  const branches = [];
  for (const e of entries) {
    if (e.placement !== "branch") continue;
    const parent = nestedUnder(e);
    if (parent) parent.childBranches.push(e);
    else branches.push(e);
  }
  sortBranches(branches);
  for (const e of entries) if (e.childBranches.length > 1) sortBranches(e.childBranches);

  const unlinked = [];
  const seenU = new Set();
  const pushUnlinked = (addr) => {
    if (!addr || addr === leadAddr || linked.has(addr) || seenU.has(addr)) return;
    seenU.add(addr);
    const node = graphLiveNode(addr, idx, { kind: "unlinked", unlinked: true });
    node.children = graphChildTree(addr, idx, new Set([addr, ...(leadAddr ? [leadAddr] : [])]), 1, linked);
    unlinked.push(node);
  };
  if (leadAddr && root.live) {
    for (const kid of idx.kidsByParent.get(leadAddr) ?? []) pushUnlinked(kid.address);
  }
  for (const addr of wsRoots) pushUnlinked(addr);
  const uScore = (n) => (n.blocked ? 0 : n.working ? 1 : 2);
  unlinked.sort((a, b) => uScore(a) - uScore(b) || a.name.localeCompare(b.name));

  const liveAddrs = new Set();
  for (const b of entries) if (b.placement === "branch") eachGraphNode(b.workers, (n) => n.live && liveAddrs.add(n.address));
  eachGraphNode(unlinked, (n) => n.live && liveAddrs.add(n.address));

  const queuedCards = entries.filter((e) => e.placement === "queued").sort((a, b) => a.order - b.order);
  const doneCards = entries.filter((e) => e.placement === "done").sort((a, b) => b.order - a.order);
  const stats = {
    liveWorkers: liveAddrs.size,
    linkedCards: entries.filter((e) => e.live && !e.isDone).length,
    workingCards: entries.filter((e) => e.working && !e.isDone).length,
    activeCards: entries.filter((e) => e.colKind === "active").length,
    gateCount: entries.filter((e) => e.colKind === "gate").length,
    askCount: entries.filter((e) => e.pendingAsks > 0).length,
    unlinkedCount: unlinked.length,
    queuedCount: queuedCards.length,
    doneCount: entries.filter((e) => e.isDone).length,
  };

  return { root, branches, unlinked, queuedCards, doneCards, stats };
}

export function buildSwarmTopology(agentsList = [], terminalsList = [], spacesList = [], machinesList = [], workspaces = [], opts = {}) {
  const { focusCtx = null, useFocusFilter = true, machineScope = "all", hideDoneSubs = false } = opts ?? {};
  const allWs = Array.isArray(workspaces) ? workspaces : [];
  const model = buildSwarmModel(agentsList, terminalsList, spacesList, machinesList);
  const norm = normalizeContext(focusCtx);
  const ctxFiltered = useFocusFilter && norm.kind !== "all" ? filterSwarmRoots(model.roots, "focus", allWs, norm) : model.roots;
  const scoped = filterSwarmRoots(ctxFiltered, machineScope);

  const refByAddr = new Map();
  const leadByAddr = new Map();
  const explicit = explicitCardTerminals(allWs);
  const refFor = (ws, card, col, softMatched) => ({
    wsId: ws.id,
    wsName: ws.name || ws.id,
    cardId: card.id,
    colName: col?.name ?? card.col ?? "",
    colKind: col?.kind ?? "queue",
    title: formatCardPresentation(card).cleanTitle || card.id,
    softMatched,
  });
  const pending = [];
  for (const ws of allWs) {
    const colById = new Map((ws?.columns ?? []).map((c) => [c.id, c]));
    if (ws?.coordinator_terminal) leadByAddr.set(ws.coordinator_terminal, { wsId: ws.id, wsName: ws.name || ws.id });
    for (const card of ws?.cards ?? []) {
      if (!card?.id) continue;
      const col = colById.get(card.col) ?? null;
      for (const tr of card.tracks ?? []) {
        if (tr?.terminal && !refByAddr.has(tr.terminal)) refByAddr.set(tr.terminal, refFor(ws, card, col, false));
      }
      if (card.agent?.terminal && !refByAddr.has(card.agent.terminal)) refByAddr.set(card.agent.terminal, refFor(ws, card, col, false));
      if (col?.kind !== "done") pending.push({ ws, card, col });
    }
  }
  for (const { ws, card, col } of pending) {
    const active = resolveActiveCardAgent(card, agentsList, terminalsList, { ws, spaces: spacesList, soft: true, exclude: explicit });
    if (active?.live && active.address && !refByAddr.has(active.address)) {
      refByAddr.set(active.address, refFor(ws, card, col, Boolean(active.softMatched)));
    }
  }

  let linkedCount = 0;
  const decorate = (nodes, seen) => {
    const out = [];
    for (const n of nodes ?? []) {
      if (!n?.address || seen.has(n.address)) continue;
      if (hideDoneSubs && (n.status === "done" || n.status === "idle")) continue;
      const nextSeen = new Set(seen);
      nextSeen.add(n.address);
      const cardRef = refByAddr.get(n.address) ?? null;
      if (cardRef) linkedCount += 1;
      out.push({ ...n, cardRef, leadOf: leadByAddr.get(n.address) ?? null, children: decorate(n.children, nextSeen) });
    }
    return out;
  };
  const roots = scoped.map((r) => {
    const cardRef = refByAddr.get(r.address) ?? null;
    if (cardRef) linkedCount += 1;
    return { ...r, cardRef, leadOf: leadByAddr.get(r.address) ?? null, children: decorate(r.children, new Set([r.address])) };
  });

  return { roots, allRoots: model.roots, spaces: model.spaces, machines: model.machines, linkedCount };
}

export function buildNeedsQueue(boardData, ctx = { kind: "all" }, agentsList = [], terminalsList = []) {
  const workspaces = Array.isArray(boardData?.workspaces) ? boardData.workspaces : [];
  const wsById = new Map(workspaces.map((w) => [w.id, w]));

  const cardLookup = new Map();
  for (const ws of workspaces) {
    const colById = new Map((ws.columns ?? []).map((c) => [c.id, c]));
    for (const card of ws.cards ?? []) {
      cardLookup.set(`${ws.id}:${card.id}`, { ws, card, col: colById.get(card.col) ?? null });
    }
  }

  const allMap = new Map();
  const addItem = (item) => {
    if (!item?.workspace_id || !item?.card_id) return;
    const key = `${item.workspace_id}:${item.card_id}`;
    const existing = allMap.get(key);
    if (!existing) allMap.set(key, item);
  };

  const normalizeRawNeed = (raw) => {
    const wsId = raw.workspace_id;
    const cardId = raw.card_id;
    const looked = cardLookup.get(`${wsId}:${cardId}`);
    const ws = looked?.ws ?? wsById.get(wsId) ?? null;
    const card = looked?.card ?? null;
    const col = looked?.col ?? null;

    const holdReason = (typeof raw.hold_reason === "string" ? raw.hold_reason.trim() : raw.hold_reason) || null;
    const staleEvidence = Boolean(raw.stale_evidence);
    const pendingDecisions =
      raw.pending_decisions !== undefined ? Math.max(0, Number(raw.pending_decisions) || 0) : countPendingDecisions(card);
    const firstPending = (card?.decisions ?? []).find((d) => d.picked === null || d.picked === undefined);
    const decisionOptionsCount = firstPending?.options?.length ?? 0;

    let needsKind = raw.needs_kind;
    if (needsKind !== "decide" && needsKind !== "approve" && needsKind !== "fix") {
      if (staleEvidence) needsKind = "fix";
      else if (pendingDecisions > 0) needsKind = "decide";
      else if (holdReason) needsKind = "fix";
      else needsKind = "approve";
    }

    const checks = Array.isArray(card?.evidence) ? card.evidence : [];
    const checksOk = raw.checks_ok ?? checks.filter((e) => e.ok).length;
    const checksTotal = raw.checks_total ?? checks.length;

    return {
      workspace_id: wsId,
      workspace_name: raw.workspace_name || ws?.name || wsId,
      workspace_group: raw.workspace_group || raw.group || ws?.group || "Personal",
      card_id: cardId,
      title: raw.title || card?.title || cardId,
      col_id: raw.col || raw.col_id || col?.id || "",
      col_name: raw.col_name || col?.name || "Review",
      approve_label: raw.approve_label || col?.approve_label || "Approve",
      stale_evidence: staleEvidence,
      hold_reason: holdReason,
      pending_decisions: pendingDecisions,
      decision_options_count: decisionOptionsCount,
      needs_kind: needsKind,
      checks_ok: checksOk,
      checks_total: checksTotal,
      owner_machine: raw.owner_machine ?? card?.owner_machine ?? null,
      attempt_epoch: raw.attempt_epoch ?? card?.attempt_epoch ?? 1,
      brief_first: raw.brief_first || card?.brief?.[0] || "",
    };
  };

  if (Array.isArray(boardData?.all_needs)) {
    for (const raw of boardData.all_needs) {
      addItem(normalizeRawNeed(raw));
    }
  } else {
    for (const g of boardData?.all_gates ?? []) {
      addItem(normalizeRawNeed(g));
    }
    for (const ws of workspaces) {
      const colById = new Map((ws.columns ?? []).map((c) => [c.id, c]));
      for (const card of ws.cards ?? []) {
        const col = colById.get(card.col);
        const holdReason = (typeof card.hold_reason === "string" ? card.hold_reason.trim() : card.hold_reason) || null;
        const staleEvidence = Boolean(card.stale_evidence);
        const pendingDecisions = countPendingDecisions(card);
        const liveAgent =
          (agentsList?.length || terminalsList?.length) ? resolveActiveCardAgent(card, agentsList, terminalsList, { ws }) : null;
        const activeWorking = Boolean(liveAgent?.live && liveAgent.working);
        const isGateReady = col?.kind === "gate" && !activeWorking;
        if (holdReason || staleEvidence || pendingDecisions > 0 || isGateReady) {
          addItem(
            normalizeRawNeed({
              workspace_id: ws.id,
              workspace_name: ws.name,
              workspace_group: ws.group,
              card_id: card.id,
              title: card.title,
              col: card.col,
              col_name: col?.name,
              approve_label: col?.approve_label,
              stale_evidence: staleEvidence,
              hold_reason: holdReason,
              pending_decisions: pendingDecisions,
              owner_machine: card.owner_machine,
              attempt_epoch: card.attempt_epoch,
            }),
          );
        }
      }
    }
  }

  const allUnfiltered = [...allMap.values()];
  const byGroup = {};
  const byWorkspace = {};
  for (const item of allUnfiltered) {
    const g = item.workspace_group || "Personal";
    byGroup[g] = (byGroup[g] ?? 0) + 1;
    byWorkspace[item.workspace_id] = (byWorkspace[item.workspace_id] ?? 0) + 1;
  }

  const norm = normalizeContext(ctx);
  const filtered = allUnfiltered.filter((item) => {
    if (norm.kind === "all") return true;
    if (norm.kind === "ws") return item.workspace_id === norm.wsId;
    if (norm.kind === "group") {
      return String(item.workspace_group || "Personal").toLowerCase() === norm.group.toLowerCase();
    }
    return true;
  });

  const decide = [];
  const approve = [];
  const fix = [];
  for (const item of filtered) {
    if (item.needs_kind === "decide") decide.push(item);
    else if (item.needs_kind === "fix") fix.push(item);
    else approve.push(item);
  }

  return {
    decide,
    approve,
    fix,
    all: filtered,
    counts: {
      total: filtered.length,
      allTotal: allUnfiltered.length,
      byGroup,
      byWorkspace,
    },
  };
}

export function trackDeps(track) {
  if (Array.isArray(track?.after)) {
    return track.after.map((s) => String(s ?? "").trim()).filter(Boolean);
  }
  if (typeof track?.after === "string" && track.after.trim()) {
    return [track.after.trim()];
  }
  return [];
}

export function orderTracks(tracks) {
  const list = Array.isArray(tracks) ? [...tracks] : [];
  if (list.length <= 1) return list;
  const byKey = new Map();
  for (const t of list) {
    if (t?.repo) byKey.set(t.repo, t);
  }
  for (const t of list) {
    if (t?.label) byKey.set(t.label, t);
  }
  const ordered = [];
  const seen = new Set();
  const visit = (t) => {
    if (!t || seen.has(t)) return;
    seen.add(t);
    for (const dep of trackDeps(t)) {
      if (byKey.has(dep)) visit(byKey.get(dep));
    }
    ordered.push(t);
  };
  for (const t of list) visit(t);
  return ordered;
}

export function countPendingDecisions(card) {
  if (!card) return 0;
  if (Array.isArray(card.decisions)) {
    return card.decisions.filter((d) => d.picked === null || d.picked === undefined).length;
  }
  return Math.max(0, Number(card.pending_decisions) || 0);
}

export function canApproveCard(card) {
  if (!card) return false;
  if (card.stale_evidence) return false;
  if (countPendingDecisions(card) > 0) return false;
  const hold = typeof card.hold_reason === "string" ? card.hold_reason.trim() : card.hold_reason;
  return !hold;
}

export function canApproveWithDecisions(card, pickedDecisions = {}) {
  if (!card || card.stale_evidence) return false;
  const decisions = Array.isArray(card.decisions) ? card.decisions : [];
  const hasPending = decisions.some((d) => d.picked === null || d.picked === undefined);
  if (hasPending) {
    return decisions.every((d) => {
      const picked = pickedDecisions[d.id] ?? d.picked;
      return picked !== null && picked !== undefined;
    });
  }
  return canApproveCard(card);
}

export function columnKindGlyph(kind) {
  if (kind === "active") return "◎";
  if (kind === "gate") return "◆";
  if (kind === "done") return "✓";
  return "○";
}

export function reorderColumns(cols, idx, dir) {
  if (!Array.isArray(cols)) return [];
  const next = [...cols];
  const target = idx + dir;
  if (idx < 0 || idx >= next.length || target < 0 || target >= next.length || target === idx) return next;
  const [moved] = next.splice(idx, 1);
  next.splice(target, 0, moved);
  return next;
}

export function removeColumnWithFallback(cols, cards, idx) {
  const colList = Array.isArray(cols) ? cols : [];
  const cardList = Array.isArray(cards) ? cards : [];
  if (colList.length <= 2 || idx < 0 || idx >= colList.length) {
    return { columns: [...colList], cards: [...cardList], removed: null, fallbackId: null };
  }
  const removed = colList[idx];
  const remaining = colList.filter((_, i) => i !== idx);
  const fallback = remaining[Math.max(0, idx - 1)] ?? remaining[0];
  const fallbackId = fallback.id;
  const columns = remaining.map((c) => ({
    ...c,
    approve_to: c.approve_to === removed.id ? null : c.approve_to,
    bounce_to: c.bounce_to === removed.id ? null : c.bounce_to,
  }));
  const nextCards = cardList.map((c) => (c?.col === removed.id ? { ...c, col: fallbackId } : c));
  return { columns, cards: nextCards, removed, fallbackId };
}

const GATE_HOOK_LABELS = {
  "commit-trunk": "Scoped commit on trunk",
  "gh-merge-squash": "Squash-merge PR",
  "gh-merge": "Merge PR",
  "gh-close-issue": "Close GitHub issue",
};

export function gateHookLabel(hook) {
  if (typeof hook !== "string") return null;
  const key = hook.trim();
  if (!key || key === "none") return null;
  return GATE_HOOK_LABELS[key] ?? null;
}

export function hasPoSummary(card) {
  if (!card || typeof card !== "object") return false;
  return Boolean(
    (typeof card.summary_changed === "string" && card.summary_changed.trim()) ||
      (typeof card.summary_verified === "string" && card.summary_verified.trim()) ||
      (typeof card.summary_risk === "string" && card.summary_risk.trim()),
  );
}

const ORCHESTRATION_MODES = {
  observer: { id: "observer", label: "Observer", short: "Observe", hint: "Manual / external lead" },
  coordinator: { id: "coordinator", label: "Coordinator", short: "Coord", hint: "AI lead wakes on events" },
  autopilot: { id: "autopilot", label: "Autopilot", short: "Auto", hint: "Fast zero-lead dispatch" },
};

export const MODE_IDS = Object.keys(ORCHESTRATION_MODES);

export function orchestrationModeOf(ws) {
  const raw = typeof ws?.orchestration_mode === "string" ? ws.orchestration_mode.trim().toLowerCase() : "";
  if (ORCHESTRATION_MODES[raw]) return raw;
  return ws?.autopilot ? "autopilot" : "observer";
}

export function modeMeta(mode) {
  return ORCHESTRATION_MODES[mode] ?? ORCHESTRATION_MODES.observer;
}

export function openAsks(card) {
  return Array.isArray(card?.asks) ? card.asks.filter((a) => a && !a.answered_at_ms) : [];
}

export function asksNeedingHuman(ws, card) {
  const asks = Array.isArray(card?.asks) ? card.asks : [];
  if (!asks.length) return [];
  const leadAttached = orchestrationModeOf(ws) === "coordinator" && Boolean(ws?.coordinator_terminal);
  const openDecisions = new Set(
    (card.decisions ?? []).filter((d) => d.picked === null || d.picked === undefined).map((d) => d.id),
  );
  return asks.filter((a) => {
    if (!a || a.answered_at_ms) return false;
    if (openDecisions.has(`dec-${a.id}`)) return false;
    return Boolean(a.escalated_to_po) || !leadAttached;
  });
}

export function isTerminalLive(addr, agentsList = [], terminalsList = []) {
  if (!addr) return false;
  const hit = (x) => x?.address === addr;
  if ((agentsList ?? []).some(hit)) return true;
  return (terminalsList ?? []).some((t) => t?.state === "live" && hit(t));
}

export function workspaceLiveSessions(ws, agentsList = [], terminalsList = [], spacesList = []) {
  if (!ws) return [];
  const spaceById = new Map((spacesList ?? []).map((sp) => [sp.id, sp]));
  return buildSwarmModel(agentsList, terminalsList, spacesList)
    .roots.filter((r) => {
      const sp = spaceById.get(r.spaceId);
      return sp ? workspaceMatchesSpace(ws, sp) : false;
    })
    .map((r) => ({
      address: r.address,
      title: r.title,
      tool: shortToolName(r.program),
      status: r.status,
      machine: r.machine ?? null,
      hasPane: Boolean(r.hasPane),
    }));
}

export function extractIssueBadge(externalRef) {
  if (typeof externalRef !== "string") return null;
  const raw = externalRef.trim();
  if (!raw) return null;
  const hash = raw.match(/(#\d+)$/);
  if (hash) return hash[1];
  const bang = raw.match(/(!\d+)$/);
  if (bang) return bang[1];
  const urlNum = raw.match(/\/(?:issues|pull|merge_requests)\/(\d+)\/?$/);
  if (urlNum) return `#${urlNum[1]}`;
  const colon = raw.indexOf(":");
  if (colon >= 0) {
    const tail = raw.slice(colon + 1).trim();
    return tail || null;
  }
  return raw;
}

const SCOPE_ALIASES = { database: "db" };

export function compactScope(scope) {
  const raw = String(scope ?? "").trim().replace(/\/+$/, "");
  if (!raw) return "";
  let s = raw.replace(/^(?:apps|packages|libs|services|modules)\//i, "");
  s = s.replace(/-shadcn$/i, "");
  if (s.includes("/")) s = s.slice(s.lastIndexOf("/") + 1);
  return SCOPE_ALIASES[s.toLowerCase()] ?? s;
}

const ticketMemo = new Map();

export function extractTicketTokens(text) {
  const src = String(text ?? "");
  const cached = ticketMemo.get(src);
  if (cached) return cached;
  const out = [];
  const seen = new Set();
  const push = (prefix, num) => {
    const key = `${prefix.toUpperCase()}-${Number(num)}`;
    if (seen.has(key)) return;
    seen.add(key);
    const n = String(Number(num));
    const p = prefix.toLowerCase();
    out.push({
      key,
      prefix: prefix.toUpperCase(),
      num: n,
      re1: new RegExp(`(^|[^a-z0-9])${p}[-_ ]?0*${n}(?![0-9])`),
      re2: n.length >= 3 ? new RegExp(`(^|[a-z_ -])0*${n}(?![0-9])`) : null,
    });
  };
  const re = /\b([A-Z]{2,5})-(\d{1,5})((?:\/\d{1,5})*)\b/gi;
  let m;
  while ((m = re.exec(src))) {
    push(m[1], m[2]);
    for (const extra of (m[3] || "").split("/").filter(Boolean)) push(m[1], extra);
  }
  if (ticketMemo.size > 500) ticketMemo.clear();
  ticketMemo.set(src, out);
  return out;
}

const presentationMemo = new WeakMap();

export function formatCardPresentation(card) {
  if (card && typeof card === "object") {
    const cached = presentationMemo.get(card);
    if (cached) return cached;
    const fresh = formatCardPresentationUncached(card);
    presentationMemo.set(card, fresh);
    return fresh;
  }
  return formatCardPresentationUncached(card);
}

function formatCardPresentationUncached(card) {
  const title = String(card?.title ?? "").trim();
  const issues = [];
  const addIssue = (ref) => {
    if (ref && !issues.includes(ref)) issues.push(ref);
  };
  addIssue(extractIssueBadge(card?.external_ref));
  const trailing = title.match(/(?:[\s,]*\(?#\d+\)?)+\s*$/);
  const body = trailing && trailing.index > 0 ? title.slice(0, trailing.index).replace(/[\s,;:·-]+$/, "") : title;
  for (const m of title.matchAll(/#(\d+)/g)) addIssue(`#${m[1]}`);

  const tracks = orderTracks(card?.tracks);
  const fullScopes = tracks.length
    ? tracks.map((t) => t?.label || t?.repo).filter(Boolean)
    : (Array.isArray(card?.scopes) ? card.scopes : []).filter(Boolean);
  const scopes = [];
  for (const full of fullScopes) {
    const short = compactScope(full);
    if (short && !scopes.some((x) => x.short === short)) scopes.push({ full: String(full), short });
  }

  return {
    id: card?.id ?? "",
    cleanTitle: body || title,
    issue: issues[0] ?? null,
    issues,
    scopes,
    scopeLabels: scopes.map((x) => x.short),
    tickets: extractTicketTokens(title),
  };
}

export function checkoutMachines(ws, localLabel = "This Mac") {
  const list = Array.isArray(ws?.checkouts) ? ws.checkouts.filter((c) => c && (c.machine || c.local)) : [];
  const out = [];
  for (const c of list) {
    const id = c.local ? "local" : String(c.machine);
    if (out.some((x) => x.id === id)) continue;
    out.push({
      id,
      label: c.local ? localLabel : String(c.machine),
      machine: c.local ? null : String(c.machine),
      local: Boolean(c.local),
      online: c.local ? true : c.online !== false,
      root: c.root || "",
      wsId: c.ws_id || ws?.id || "",
    });
  }
  out.sort((a, b) => Number(b.local) - Number(a.local));
  return out;
}

export function formatCheckoutSummary(ws, localLabel = "This Mac") {
  const machinesList = checkoutMachines(ws, localLabel);
  if (!machinesList.length) {
    return ws?.remote_machine ? String(ws.remote_machine) : "";
  }
  const names = machinesList.map((m) => m.label).join(", ");
  if (machinesList.length === 1) return names;
  return `${machinesList.length} Macs · ${names}`;
}

export function redactRepoUrl(url) {
  const raw = String(url ?? "").trim();
  if (!raw) return "";
  return raw.replace(/([a-z][a-z0-9+.-]*:\/\/)[^/@\s]*@/gi, "$1");
}

export function wsSyncBadge(ws) {
  if (!ws) return null;
  const mode = ws.sync_mode || (ws.remote_machine ? "remote-bridge" : "local");
  if (mode === "hybrid") {
    const st = ws.sync_state ?? {};
    if (st.status === "error") return { kind: "hybrid", label: "Sync error", tone: "red", detail: redactRepoUrl(st.error || "") };
    if (st.status === "synced" || st.last_sync_ms) return { kind: "hybrid", label: "Hybrid synced", tone: "green", detail: redactRepoUrl(st.repo) };
    return { kind: "hybrid", label: "Hybrid", tone: null, detail: redactRepoUrl(st.repo) };
  }
  if (mode === "remote-bridge" || ws.remote_machine) {
    const remote = ws.remote_machine || checkoutMachines(ws).find((m) => !m.local)?.machine || "remote";
    const offline = Boolean(ws.remote_offline) || checkoutMachines(ws).some((m) => m.machine === remote && !m.online);
    if (offline) return { kind: "remote", label: "Offline", tone: "red", detail: remote };
    return { kind: "remote", label: `Remote · ${remote}`, tone: null, detail: remote };
  }
  return null;
}

export function parsePlanLinesToBatch(text) {
  if (typeof text !== "string" || !text.trim()) return [];
  const items = [];
  for (const raw of text.split(/\r?\n/)) {
    let line = raw.trim();
    if (!line) continue;
    line = line.replace(/^(?:[-*•]\s+(?:\[[ xX]\]\s+)?|\d+[.)]\s+)/, "").trim();
    if (!line) continue;

    let priority = 0;
    if (/^!+/.test(line)) {
      priority = 1;
      line = line.replace(/^!+\s*/, "").trim();
    }

    const needs = [];
    line = line.replace(/\(\s*needs\s*:\s*([^)]*)\)/gi, (_m, body) => {
      for (const tok of String(body).split(/[,\s]+/)) {
        const clean = tok.trim();
        if (clean && !needs.includes(clean)) needs.push(clean);
      }
      return " ";
    });

    const scopes = [];
    line = line.replace(/\[([^\]]+)\]/g, (_m, body) => {
      for (const tok of String(body).split(",")) {
        const clean = tok.trim();
        if (clean && !scopes.includes(clean)) scopes.push(clean);
      }
      return " ";
    });

    const title = line.replace(/\s+/g, " ").trim();
    if (!title) continue;
    items.push({ title, scopes, needs, priority });
    if (items.length >= 25) break;
  }
  return items;
}

export function resolveScreenshotPath(wsRoot, shotPath, homeDir = null) {
  if (typeof shotPath !== "string") return null;
  const raw = shotPath.trim();
  if (!raw) return null;
  if (raw.startsWith("/")) return raw;
  if (raw.startsWith("~/")) {
    return homeDir ? `${String(homeDir).replace(/\/+$/, "")}${raw.slice(1)}` : raw;
  }
  if (typeof wsRoot === "string" && wsRoot.trim()) {
    return `${wsRoot.trim().replace(/\/+$/, "")}/${raw.replace(/^\.\//, "")}`;
  }
  return raw;
}

export class BellEngine {
  constructor(initial = {}) {
    this.items = Array.isArray(initial.items) ? initial.items : [];
    this.settings = mergeSettings(initial.settings);
    this.paneBlockedDebounceMs =
      typeof initial.paneBlockedDebounceMs === "number" ? initial.paneBlockedDebounceMs : PANE_BLOCKED_DEBOUNCE_MS;
    this.subBlockedDebounceMs =
      typeof initial.subBlockedDebounceMs === "number" ? initial.subBlockedDebounceMs : SUB_BLOCKED_DEBOUNCE_MS;
    this.prevAgents = new Map();
    this.prevRoutines = new Map();
    this.prevBoardGates = new Set();
    this.pendingBlocked = new Map();
    this.notifiedBlocked = new Set();
    this.seededAgents = false;
    this.seededRoutines = false;
    this.seededBoard = false;
  }

  snapshot() {
    return { items: this.items.slice(0, MAX_ITEMS), settings: this.settings };
  }

  // Debounces transient `blocked` flickers from hc false-positive auth scans and clears unpinned alerts on resume.
  observeAgents(agentsList = [], terminalsList = [], spacesList = [], focusedInfo = null, now = Date.now(), focusCtx = null) {
    const spaceById = new Map((spacesList ?? []).map((s) => [s.id, s]));
    const termByAddr = new Map((terminalsList ?? []).filter((t) => t?.address).map((t) => [t.address, t]));
    const deliveries = [];
    let changed = false;

    const current = new Map();
    for (const a of agentsList ?? []) {
      if (!a?.address) continue;
      const sp = spaceById.get(a.space);
      const term = termByAddr.get(a.address);
      current.set(a.address, {
        address: a.address,
        status: normalizeStatus(a.status),
        reason: blockedReason(term),
        title: cleanTitle(a.tab_name && !/^\d+$/.test(a.tab_name) ? a.tab_name : a.title, a.address),
        spaceId: a.space ?? "",
        spaceName: a.space_name || sp?.name || "Local",
        machine: sp?.machine ?? machineOf(a.address),
        hasPane: true,
      });
    }
    for (const t of terminalsList ?? []) {
      if (!t?.address || t.state !== "live" || !t.parent || current.has(t.address)) continue;
      const parentInfo = current.get(t.parent);
      const status = normalizeStatus(t.status);
      current.set(t.address, {
        address: t.address,
        status,
        reason: blockedReason(t),
        title: cleanTitle(t.name || t.template || t.program?.name, t.address),
        spaceId: parentInfo?.spaceId ?? "",
        spaceName: parentInfo?.spaceName ?? (machineOf(t.address) || "Local"),
        machine: machineOf(t.address) ?? parentInfo?.machine ?? null,
        hasPane: false,
      });
    }

    const blockedDetail = (info) => {
      const base = info.machine ? `Needs input on ${info.machine}` : "Waiting for your input";
      return info.reason ? `${base} (${info.reason})` : base;
    };

    if (!this.seededAgents) {
      for (const [addr, info] of current) {
        this.prevAgents.set(addr, info.status);
        if (info.status === "blocked") this.notifiedBlocked.add(addr);
        if (info.status === "blocked" || info.status === "error") {
          const key = `agent:${addr}`;
          if (!this.items.some((x) => x.key === key)) {
            this.upsertItem({
              key,
              source: "agent",
              address: addr,
              hasPane: info.hasPane,
              title: info.title,
              detail: info.status === "blocked" ? blockedDetail(info) : "Stopped with an error",
              kind: info.status,
              spaceId: info.spaceId,
              spaceName: info.spaceName,
              machine: info.machine,
              at: now,
              unread: true,
              pinnedUnread: false,
            });
            changed = true;
          }
        }
      }
      this.seededAgents = true;
      return { changed, deliveries, nextCheckInMs: null };
    }

    const focusedAddr = focusedInfo?.terminal ?? null;
    for (const [addr, info] of current) {
      const prev = this.prevAgents.get(addr);
      this.prevAgents.set(addr, info.status);

      let eventKind = null;
      let detail = "";
      if (info.status === "blocked") {
        if (!this.notifiedBlocked.has(addr)) {
          const delayMs = info.hasPane ? this.paneBlockedDebounceMs : this.subBlockedDebounceMs;
          let pending = this.pendingBlocked.get(addr);
          if (!pending) {
            pending = { since: now, delayMs };
            this.pendingBlocked.set(addr, pending);
          }
          if (delayMs <= 0 || now - pending.since >= pending.delayMs) {
            this.pendingBlocked.delete(addr);
            this.notifiedBlocked.add(addr);
            eventKind = "blocked";
            detail = blockedDetail(info);
          }
        }
      } else {
        this.pendingBlocked.delete(addr);
        this.notifiedBlocked.delete(addr);

        if (info.status === "working") {
          const idx = this.items.findIndex((it) => it.key === `agent:${addr}` && it.kind === "blocked" && !it.pinnedUnread);
          if (idx >= 0) {
            this.items.splice(idx, 1);
            changed = true;
          }
        }

        if (info.status === "error" && prev !== "error") {
          eventKind = "error";
          detail = info.hasPane ? "Agent stopped with an error" : "Sub-session exited with an error";
        } else if (prev === "working" && (info.status === "done" || info.status === "idle") && info.hasPane) {
          eventKind = "done";
          detail = "Agent finished";
        }
      }

      if (eventKind) {
        const level = this.settings.levels[eventKind] ?? "chip";
        if (level !== "off") {
          const item = this.upsertItem({
            key: `agent:${addr}`,
            source: "agent",
            address: addr,
            hasPane: info.hasPane,
            title: info.title,
            detail,
            kind: eventKind,
            spaceId: info.spaceId,
            spaceName: info.spaceName,
            machine: info.machine,
            at: now,
            unread: focusedAddr !== addr,
            pinnedUnread: false,
          });
          changed = true;
          const d = this.planDelivery(item, level, focusCtx);
          if (d) deliveries.push(d);
        }
      }
    }

    for (const addr of [...this.prevAgents.keys()]) {
      if (!current.has(addr)) {
        this.prevAgents.delete(addr);
        this.pendingBlocked.delete(addr);
        this.notifiedBlocked.delete(addr);
      }
    }

    if (focusedAddr) {
      for (const item of this.items) {
        if (item.source === "agent" && item.address === focusedAddr && item.unread && !item.pinnedUnread) {
          item.unread = false;
          changed = true;
        }
      }
    }

    let nextCheckInMs = null;
    for (const p of this.pendingBlocked.values()) {
      const rem = Math.max(0, p.delayMs - (now - p.since));
      if (nextCheckInMs === null || rem < nextCheckInMs) nextCheckInMs = rem;
    }

    return { changed, deliveries, nextCheckInMs };
  }

  observeRoutines(routinesView, now = Date.now(), focusCtx = null) {
    const deliveries = [];
    let changed = false;
    if (!routinesView?.routines) return { changed, deliveries };

    const activeAsks = new Set();
    for (const r of routinesView.routines) {
      const latest = (r.runs ?? [])[0];
      if (!latest) continue;
      const runKey = `${r.slug}:${latest.id}`;
      const prevStatus = this.prevRoutines.get(runKey);
      this.prevRoutines.set(runKey, latest.status);

      const key = `routine:${runKey}`;
      if (latest.status === "waiting_approval" && latest.pending_ask) {
        activeAsks.add(key);
        const isNew = prevStatus !== "waiting_approval";
        const item = this.upsertItem({
          key,
          source: "routine",
          slug: r.slug,
          runId: latest.id,
          title: `${r.name}: ${latest.pending_ask.title}`,
          detail: latest.pending_ask.summary || "Waiting for your approval to continue",
          kind: "approval",
          spaceId: `routine:${r.slug}`,
          spaceName: r.name,
          machine: null,
          ask: latest.pending_ask,
          worktreePath: latest.worktree_path ?? null,
          at: latest.pending_ask.asked_at || now,
          unread: true,
          pinnedUnread: false,
        });
        if (isNew) {
          changed = true;
          if (this.seededRoutines) {
            const d = this.planDelivery(item, this.settings.levels.routine ?? "system", focusCtx);
            if (d) deliveries.push(d);
          }
        }
      } else if (prevStatus && prevStatus !== latest.status && (latest.status === "failed" || (latest.status === "ok" && latest.unread))) {
        const level = this.settings.levels.routine ?? "system";
        if (level !== "off") {
          const item = this.upsertItem({
            key,
            source: "routine",
            slug: r.slug,
            runId: latest.id,
            title: r.name,
            detail: latest.outcome_note || (latest.status === "failed" ? "Routine failed" : "Routine completed"),
            kind: latest.status === "failed" ? "error" : "done",
            spaceId: `routine:${r.slug}`,
            spaceName: r.name,
            machine: null,
            ask: null,
            worktreePath: latest.worktree_path ?? null,
            at: latest.finished_at || now,
            unread: true,
            pinnedUnread: false,
          });
          changed = true;
          const d = this.planDelivery(item, level, focusCtx);
          if (d) deliveries.push(d);
        }
      }
    }

    for (const item of this.items) {
      if (item.source === "routine" && item.kind === "approval" && !activeAsks.has(item.key)) {
        item.ask = null;
        item.kind = "done";
        item.unread = false;
        changed = true;
      }
    }

    this.seededRoutines = true;
    return { changed, deliveries };
  }

  observeBoardGates(boardView, now = Date.now(), focusCtx = null) {
    const deliveries = [];
    let changed = false;
    const rawGates = Array.isArray(boardView?.all_gates) ? boardView.all_gates : null;
    const rawNeeds = Array.isArray(boardView?.all_needs) ? boardView.all_needs : null;
    const boardWorkspaces = Array.isArray(boardView?.workspaces) ? boardView.workspaces : [];
    if (!boardView || (!rawGates && !rawNeeds && !boardWorkspaces.length)) return { changed, deliveries };

    const level = this.settings.levels.board ?? this.settings.levels.routine ?? "system";
    const activeKeys = new Set();
    const combined = new Map();
    for (const g of rawNeeds ?? []) {
      if (g?.workspace_id && g?.card_id) combined.set(`${g.workspace_id}:${g.card_id}`, g);
    }
    for (const g of rawGates ?? []) {
      if (g?.workspace_id && g?.card_id && !combined.has(`${g.workspace_id}:${g.card_id}`)) {
        combined.set(`${g.workspace_id}:${g.card_id}`, g);
      }
    }
    for (const ws of boardWorkspaces) {
      for (const card of ws?.cards ?? []) {
        const ask = asksNeedingHuman(ws, card)[0];
        if (!ask) continue;
        const ck = `${ws.id}:${card.id}`;
        const base = combined.get(ck);
        const col = (ws.columns ?? []).find((c) => c.id === card.col);
        combined.set(ck, {
          workspace_id: ws.id,
          workspace_name: ws.name,
          workspace_group: ws.group,
          card_id: card.id,
          title: card.title,
          col: card.col,
          col_name: col?.name,
          owner_machine: card.owner_machine,
          ...(base ?? {}),
          ask_id: ask.id,
          ask_question: String(ask.question ?? "").trim(),
        });
      }
    }

    for (const g of combined.values()) {
      const key = `board:${g.workspace_id}:${g.card_id}`;
      activeKeys.add(key);

      if (level === "off") continue;

      const isNew = !this.prevBoardGates.has(key);
      this.prevBoardGates.add(key);

      const existing = this.items.find((x) => x.key === key);
      const staleEvidence = Boolean(g.stale_evidence);
      const holdReason = (typeof g.hold_reason === "string" ? g.hold_reason.trim() : g.hold_reason) || null;
      const pendingDecisions = Math.max(0, Number(g.pending_decisions) || 0);
      const colName = g.col_name || "Review";
      const askId = g.ask_id ?? null;
      const question = askId ? g.ask_question || "Worker question" : null;
      const parts = [colName];
      if (question) parts.push(`Question: ${question}`);
      else if (pendingDecisions > 0) parts.push("Decision required");
      else if (holdReason) parts.push(`Hold: ${holdReason}`);
      else if (staleEvidence) parts.push("Checks outdated — mark current");
      else if (g.brief_first) parts.push(g.brief_first);
      const detail = parts.join(" · ");
      const title = `${g.card_id}: ${g.title || g.card_id}`;
      const approveLabel = g.approve_label || "Approve";
      const workspaceName = g.workspace_name || g.workspace_id;
      const group = g.workspace_group || g.group || "";

      const nextItem = {
        key,
        source: "board",
        kind: "approval",
        workspaceId: g.workspace_id,
        workspaceName,
        group,
        cardId: g.card_id,
        colId: g.col_id || g.col || "",
        colName,
        approveLabel,
        staleEvidence,
        holdReason,
        pendingDecisions,
        askId,
        question,
        title,
        detail,
        spaceId: `board:${g.workspace_id}`,
        spaceName: workspaceName,
        machine: g.owner_machine ?? null,
        at: existing?.at ?? now,
        unread: existing ? Boolean(existing.unread) : true,
        pinnedUnread: existing ? Boolean(existing.pinnedUnread) : false,
      };
      const mutated =
        !existing ||
        existing.title !== nextItem.title ||
        existing.detail !== nextItem.detail ||
        existing.colId !== nextItem.colId ||
        existing.group !== nextItem.group ||
        existing.approveLabel !== nextItem.approveLabel ||
        existing.staleEvidence !== nextItem.staleEvidence ||
        existing.holdReason !== nextItem.holdReason ||
        existing.pendingDecisions !== nextItem.pendingDecisions ||
        existing.askId !== nextItem.askId;
      if (isNew || !existing) {
        const item = this.upsertItem(nextItem);
        changed = true;
        if (isNew && this.seededBoard) {
          const d = this.planDelivery(item, level, focusCtx);
          if (d) deliveries.push(d);
        }
      } else if (mutated) {
        const freshAsk = Boolean(nextItem.askId && existing.askId !== nextItem.askId);
        Object.assign(existing, nextItem);
        if (freshAsk) existing.unread = true;
        changed = true;
        if (freshAsk && this.seededBoard) {
          const d = this.planDelivery(existing, level, focusCtx);
          if (d) deliveries.push(d);
        }
      }
    }

    for (const key of [...this.prevBoardGates]) {
      if (!activeKeys.has(key)) this.prevBoardGates.delete(key);
    }

    for (let i = this.items.length - 1; i >= 0; i--) {
      const item = this.items[i];
      if (item.source === "board" && item.kind === "approval" && !activeKeys.has(item.key)) {
        this.items.splice(i, 1);
        changed = true;
      }
    }

    this.seededBoard = true;
    return { changed, deliveries };
  }

  planDelivery(item, level, focusCtx = null) {
    if (!level || level === "off" || level === "chip") return null;
    const machineKey = item.machine ?? "local";
    if (this.settings.mutedMachines.includes(machineKey)) return null;
    if (item.spaceId && this.settings.mutedSpaces.includes(item.spaceId)) return null;
    if (focusCtx?.ctx) {
      const norm = normalizeContext(focusCtx.ctx);
      if (norm.kind !== "all" && !isSpaceInContext(item, focusCtx.workspaces ?? [], norm)) {
        return null;
      }
    }
    return {
      system: level === "system",
      sound: level === "system" || level === "sound",
      soundPath: this.settings.soundPath,
      volume: this.settings.volume,
      item,
    };
  }

  splitByContext(workspaces = [], ctx = { kind: "all" }, { onlyUnread = false } = {}) {
    const norm = normalizeContext(ctx);
    const list = onlyUnread ? this.items.filter((it) => it.unread || it.kind === "approval") : this.items;
    if (norm.kind === "all") return { inFocus: [...list], outOfFocus: [] };
    const inFocus = [];
    const outOfFocus = [];
    for (const item of list) {
      if (isSpaceInContext(item, workspaces, norm)) inFocus.push(item);
      else outOfFocus.push(item);
    }
    return { inFocus, outOfFocus };
  }

  countsForContext(workspaces = [], ctx = { kind: "all" }) {
    const norm = normalizeContext(ctx);
    let unread = 0;
    let urgent = 0;
    let mutedUnread = 0;
    let totalUnread = 0;
    for (const it of this.items) {
      if (!it.unread) continue;
      totalUnread += 1;
      if (norm.kind === "all" || isSpaceInContext(it, workspaces, norm)) {
        unread += 1;
        if (it.kind === "blocked" || it.kind === "error" || it.kind === "approval") urgent += 1;
      } else {
        mutedUnread += 1;
      }
    }
    return { unread, urgent, mutedUnread, totalUnread };
  }

  upsertItem(next) {
    const idx = this.items.findIndex((x) => x.key === next.key);
    if (idx >= 0) this.items.splice(idx, 1);
    this.items.unshift(next);
    if (this.items.length > MAX_ITEMS) this.items.length = MAX_ITEMS;
    return next;
  }

  markRead(key) {
    const it = this.items.find((x) => x.key === key);
    if (!it) return false;
    it.unread = false;
    it.pinnedUnread = false;
    return true;
  }

  markUnread(key) {
    const it = this.items.find((x) => x.key === key);
    if (!it) return false;
    it.unread = true;
    it.pinnedUnread = true;
    return true;
  }

  toggleUnread(key) {
    const it = this.items.find((x) => x.key === key);
    if (!it) return false;
    return it.unread ? this.markRead(key) : this.markUnread(key);
  }

  markAllRead() {
    for (const it of this.items) {
      it.unread = false;
      it.pinnedUnread = false;
    }
  }

  clearRead() {
    this.items = this.items.filter((it) => it.unread || it.kind === "approval");
  }

  toggleMuteSpace(spaceId) {
    if (!spaceId) return;
    const set = new Set(this.settings.mutedSpaces);
    if (set.has(spaceId)) set.delete(spaceId);
    else set.add(spaceId);
    this.settings.mutedSpaces = [...set];
  }

  toggleMuteMachine(machineKey) {
    const key = machineKey || "local";
    const set = new Set(this.settings.mutedMachines);
    if (set.has(key)) set.delete(key);
    else set.add(key);
    this.settings.mutedMachines = [...set];
  }

  setLevel(category, level) {
    this.settings.levels = { ...this.settings.levels, [category]: level };
  }

  setSound(path) {
    if (path) this.settings.soundPath = path;
  }

  setVolume(vol) {
    this.settings.volume = Math.max(0, Math.min(100, Math.round(Number(vol) || 0)));
  }

  counts() {
    let unread = 0;
    let urgent = 0;
    for (const it of this.items) {
      if (!it.unread) continue;
      unread += 1;
      if (it.kind === "blocked" || it.kind === "error" || it.kind === "approval") urgent += 1;
    }
    return { unread, urgent };
  }
}

function mergeSettings(raw) {
  const s = raw && typeof raw === "object" ? raw : {};
  return {
    levels: { ...DEFAULT_SETTINGS.levels, ...(s.levels ?? {}) },
    soundPath: typeof s.soundPath === "string" && s.soundPath ? s.soundPath : DEFAULT_SETTINGS.soundPath,
    volume: typeof s.volume === "number" ? Math.max(0, Math.min(100, s.volume)) : DEFAULT_SETTINGS.volume,
    mutedSpaces: Array.isArray(s.mutedSpaces) ? s.mutedSpaces : [],
    mutedMachines: Array.isArray(s.mutedMachines) ? s.mutedMachines : [],
  };
}
